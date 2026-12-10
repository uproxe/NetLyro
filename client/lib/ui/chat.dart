// Переписка с собеседником: сообщения, смайлики, файлы (скрепка или перетаскиванием в окно на компьютере),
// правка и удаление. Тот же экран — для «Избранного» (заметки и файлы для себя: без звонков и отметок о доставке).

import 'dart:io';

import 'package:emoji_picker_flutter/emoji_picker_flutter.dart';
import 'package:flutter/foundation.dart' as foundation;
import 'package:flutter/material.dart';
import 'package:flutter/services.dart';

import '../core/bridge.dart';
import '../core/calls.dart';
import '../core/desktop.dart';
import '../core/platform.dart';
import 'common.dart';
import 'contacts.dart';
import 'home.dart' show AppState;

const _imageExt = {'jpg', 'jpeg', 'png', 'gif', 'webp', 'bmp'};

class ChatScreen extends StatefulWidget {
  const ChatScreen({super.key, required this.login, required this.name});
  final String login;
  final String name;

  @override
  State<ChatScreen> createState() => _ChatScreenState();
}

class _ChatScreenState extends State<ChatScreen> with EngineEvents, WidgetsBindingObserver {
  final List<Map<String, dynamic>> msgs = [];
  final text = TextEditingController();
  final focus = FocusNode();
  final scroll = ScrollController();
  Map<String, dynamic> contact = {};
  bool loading = true;
  bool hasMore = true;
  bool loadingMore = false;
  bool emoji = false;
  bool direct = false;
  bool relay = false;
  Map<String, dynamic>? editing;
  /// «Избранное»: логин → имя собеседника (для сохранённого из переписки).
  Map<String, String> names = {};
  late final Debounced markRead = Debounced(_markRead, const Duration(milliseconds: 400));

  String get login => widget.login;
  bool get saved => login == savedChat;

  @override
  void initState() {
    super.initState();
    WidgetsBinding.instance.addObserver(this);
    Desktop.addDropTarget(_onDrop);
    openChat = login;
    Engine.I.req('chat.open', {'chat': login, 'open': true}).catchError((_) => null);
    _loadContact();
    _load();
    scroll.addListener(_onScroll);
    listen('message', (v) {
      final m = (v['msg'] as Map).cast<String, dynamic>();
      if (m['chat'] != login) return;
      setState(() => _upsert(m));
      if (m['outgoing'] != true) markRead();
    });
    listen('deleted', (v) {
      if (v['chat'] == login) setState(() => msgs.removeWhere((m) => m['id'] == v['id']));
    });
    listen('file.progress', (v) {
      if (v['chat'] != login) return;
      final i = msgs.indexWhere((m) => m['id'] == v['msg_id']);
      if (i < 0) return;
      setState(() {
        final f = Map<String, dynamic>.from(msgs[i]['file'] as Map);
        f['bytes'] = v['bytes'];
        msgs[i] = {...msgs[i], 'file': f};
      });
    });
    listen('file.preparing', (v) {
      if (v['chat'] == login) toast(saved ? 'Кладу «${v['name']}» в Избранное…' : 'Готовлю «${v['name']}» к отправке…');
    });
    listen('contacts', (_) => _loadContact());
    listen('presence', (v) {
      if (v['login'] == login) setState(() => contact = {...contact, 'online': v['online']});
    });
    listen('peer', (v) {
      if (v['login'] == login && v['own'] != true) {
        setState(() {
          direct = v['connected'] == true;
          relay = v['relay'] == true;
        });
      }
    });
  }

  @override
  void dispose() {
    WidgetsBinding.instance.removeObserver(this);
    Desktop.removeDropTarget(_onDrop);
    if (openChat == login) openChat = null;
    Engine.I.req('chat.open', {'chat': login, 'open': false}).catchError((_) => null);
    markRead.cancel();
    text.dispose();
    focus.dispose();
    scroll.dispose();
    super.dispose();
  }

  @override
  void didChangeAppLifecycleState(AppLifecycleState state) {
    if (state == AppLifecycleState.resumed) markRead();
  }

  Future<void> _markRead() async {
    if (!mounted) return;
    final s = WidgetsBinding.instance.lifecycleState;
    if (s != null && s != AppLifecycleState.resumed) return;
    try {
      await Engine.I.req('messages.read', {'chat': login});
    } catch (_) {}
  }

  Future<void> _loadContact() async {
    try {
      final all = await Engine.I.reqList('contacts.list');
      final c = all.firstWhere((x) => x['login'] == login, orElse: () => {});
      if (mounted) {
        setState(() {
          contact = c;
          names = {for (final x in all) '${x['login']}': '${x['name']}'};
        });
      }
    } catch (_) {}
  }

  int _lamport(Map m) => (m['lamport'] as num?)?.toInt() ?? 0;

  void _upsert(Map<String, dynamic> m) {
    final i = msgs.indexWhere((x) => x['id'] == m['id']);
    if (i >= 0) {
      msgs[i] = m;
      return;
    }
    // Новые обычно в конце; старые (синхронизация) — на своё место.
    var at = msgs.length;
    while (at > 0 && _lamport(msgs[at - 1]) > _lamport(m)) {
      at--;
    }
    msgs.insert(at, m);
  }

  Future<void> _load() async {
    try {
      final list = await Engine.I.reqList('messages.list', {'chat': login, 'limit': 60});
      if (!mounted) return;
      setState(() {
        msgs
          ..clear()
          ..addAll(list);
        hasMore = list.length >= 60;
        loading = false;
      });
      markRead();
    } catch (e) {
      if (mounted) setState(() => loading = false);
      showError(e);
    }
  }

  void _onScroll() {
    if (!hasMore || loadingMore || msgs.isEmpty) return;
    if (scroll.position.pixels > scroll.position.maxScrollExtent - 400) _loadMore();
  }

  Future<void> _loadMore() async {
    loadingMore = true;
    try {
      final list = await Engine.I.reqList('messages.list', {'chat': login, 'before': _lamport(msgs.first), 'limit': 60});
      if (!mounted) return;
      setState(() {
        for (final m in list) {
          _upsert(m);
        }
        hasMore = list.length >= 60;
      });
    } catch (_) {
    } finally {
      loadingMore = false;
    }
  }

  Future<void> _send() async {
    final t = text.text.trim();
    if (t.isEmpty) return;
    final ed = editing;
    text.clear();
    setState(() => editing = null);
    try {
      if (ed != null) {
        await Engine.I.req('messages.edit', {'id': ed['id'], 'text': t});
      } else {
        await Engine.I.req('messages.send', {'chat': login, 'text': t});
      }
    } catch (e) {
      text.text = t;
      showError(e);
    }
    focus.requestFocus();
  }

  Future<void> _attach() async {
    final files = await pickFilesOrToast(title: saved ? 'Файл в Избранное' : 'Файл для ${widget.name}');
    final paths = <String>[];
    for (final f in files) {
      final p = f.path;
      if (p == null) {
        toast('Не удалось прочитать «${f.name}».');
      } else {
        paths.add(p);
      }
    }
    await _sendFiles(paths);
  }

  /// Экран чата сейчас на виду (не под другим экраном или окном).
  bool get _onTop => mounted && (ModalRoute.of(context)?.isCurrent ?? false);

  /// Файлы, брошенные в окно (компьютер), — в этот чат, если он на виду.
  bool _onDrop(List<String> paths) {
    if (!_onTop) return false;
    _sendFiles(paths);
    return true;
  }

  Future<void> _sendFiles(List<String> paths) async {
    for (final p in paths) {
      final name = p.split(Platform.pathSeparator).last;
      if (FileSystemEntity.isDirectorySync(p)) {
        toast('«$name» — папка. Отправить можно только файлы (папку — архивом).');
        continue;
      }
      if (!File(p).existsSync()) {
        toast('Нет доступа к «$name». Выберите файл скрепкой.');
        continue;
      }
      await guard(() => Engine.I.req('files.send', {'chat': login, 'path': p}));
    }
  }

  Future<void> _acceptKey() async {
    final ok = await confirm(
      context,
      'Принять новый ключ?',
      'Ключ аккаунта ${widget.name} сменился. Так бывает, если собеседник сбросил аккаунт, — '
          'но так же выглядела бы и подмена. Лучше сначала сверить защитный код лично или по телефону.',
      ok: 'Принять',
    );
    if (ok) await guard(() => Engine.I.req('contacts.accept_key', {'login': login}));
  }

  Future<void> _call() async {
    try {
      await Calls.I.start(login);
    } catch (e) {
      toast(e is EngineError ? humanError(e) : '$e'.replaceFirst('Bad state: ', ''));
    }
  }

  void _menu(Map<String, dynamic> m, Offset? at) async {
    final mine = m['outgoing'] == true;
    final isText = m['kind'] == 'text';
    final isCall = m['kind'] == 'call';
    final f = (m['file'] as Map?)?.cast<String, dynamic>();
    final savedFile = f != null && f['saved'] == true;
    // Файл из переписки — в Избранное, если он есть на этом устройстве.
    final fileHere = f != null && !savedFile && '${f['path']}'.isNotEmpty && (mine || f['state'] == 'done');
    final actions = <(IconData, String, String)>[
      if (isCall) (Icons.call, 'Позвонить', 'call'),
      if (isText) (Icons.copy, 'Копировать', 'copy'),
      if ((isText || fileHere) && !saved) (Icons.bookmark_add_outlined, 'В Избранное', 'save'),
      if (savedFile && f['state'] == 'done') ...[
        (Icons.open_in_new, 'Открыть', 'sopen'),
        (Icons.download_outlined, 'Сохранить в загрузки', 'sexport'),
        (Icons.phonelink_erase_outlined, 'Убрать с этого устройства', 'sdrop'),
      ],
      if (mine && isText && (saved || (m['status'] != 'read' && m['status'] != 'failed')))
        (Icons.edit, 'Изменить', 'edit'),
      if (f != null && f['state'] == 'done' && '${f['path']}'.isNotEmpty) ...[
        (Icons.open_in_new, 'Открыть', 'open'),
        if (isDesktop) (Icons.folder_open, 'Показать в папке', 'folder'),
      ],
      if (f != null && !['done', 'cancelled', 'rejected', 'elsewhere'].contains(f['state']))
        (Icons.cancel_outlined, 'Отменить передачу', 'cancel'),
      (Icons.delete_outline, saved ? (savedFile ? 'Удалить на всех своих устройствах' : 'Удалить') : 'Удалить у меня', 'del'),
      // Запись о звонке у каждого своя — удалить её у собеседника нельзя.
      if (mine && !isCall && !saved) (Icons.delete_forever_outlined, 'Удалить у всех', 'delall'),
    ];
    String? r;
    if (at != null && isDesktop) {
      r = await showMenu<String>(
        context: context,
        position: RelativeRect.fromLTRB(at.dx, at.dy, at.dx, at.dy),
        items: [
          for (final a in actions)
            PopupMenuItem(value: a.$3, child: Row(children: [Icon(a.$1, size: 18), const SizedBox(width: 12), Text(a.$2)])),
        ],
      );
    } else {
      r = await showModalBottomSheet<String>(
        context: context,
        builder: (c) => SafeArea(
          child: Column(mainAxisSize: MainAxisSize.min, children: [
            for (final a in actions) ListTile(leading: Icon(a.$1), title: Text(a.$2), onTap: () => Navigator.pop(c, a.$3)),
          ]),
        ),
      );
    }
    if (!mounted || r == null) return;
    switch (r) {
      case 'call':
        _call();
      case 'copy':
        copyText('${m['text']}');
      case 'save':
        try {
          await Engine.I.req('messages.save', {'id': m['id']});
          toast('Сохранено в Избранное');
        } catch (e) {
          showError(e);
        }
      case 'edit':
        setState(() {
          editing = m;
          text.text = '${m['text']}';
        });
        focus.requestFocus();
      case 'open':
        guard(() => openFile('${f!['path']}', ''));
      case 'folder':
        guard(() => openFolder('${f!['path']}'));
      case 'cancel':
        guard(() => Engine.I.req('files.cancel', {'id': f!['id']}));
      case 'sopen':
        openSavedFile('${f!['id']}');
      case 'sexport':
        saveSavedFile('${f!['id']}');
      case 'sdrop':
        dropSavedFile(context, '${f!['id']}');
      case 'del':
        if (savedFile) {
          final ok = await confirm(context, 'Удалить файл?',
              'Файл и запись о нём удалятся на всех ваших устройствах — восстановить будет нельзя.',
              ok: 'Удалить', danger: true);
          if (!ok) return;
        }
        guard(() => Engine.I.req('messages.delete', {'id': m['id'], 'for_all': false}));
      case 'delall':
        final ok = await confirm(context, 'Удалить у всех?',
            'Сообщение исчезнет и у ${widget.name} — на всех его устройствах, когда они будут в сети.',
            ok: 'Удалить', danger: true);
        if (ok) guard(() => Engine.I.req('messages.delete', {'id': m['id'], 'for_all': true}));
    }
  }

  @override
  Widget build(BuildContext context) {
    final online = contact['online'] == true;
    final sub = direct
        ? (relay ? 'в сети · связь через сервер' : 'в сети · напрямую')
        : online
            ? 'в сети'
            : 'не в сети — сообщения уйдут, когда появится';
    // Тот же фон с узором, что и у списка чатов; сверху — подсказка, когда в окно тащат файлы.
    return PatternBackground(child: Stack(fit: StackFit.expand, children: [
      _scaffold(sub, online),
      if (Desktop.supported)
        ValueListenableBuilder<bool>(
          valueListenable: Desktop.dragging,
          builder: (context, drag, _) => drag && _onTop
              ? _DropHint(to: saved ? null : '${contact['name'] ?? widget.name}')
              : const SizedBox.shrink(),
        ),
    ]));
  }

  Widget _scaffold(String sub, bool online) {
    return Scaffold(
      backgroundColor: Colors.transparent,
      appBar: saved ? _savedBar() : AppBar(
        titleSpacing: 0,
        title: InkWell(
          onTap: () => Navigator.push(context, MaterialPageRoute(builder: (_) => ContactScreen(login: login))),
          child: Row(children: [
            Avatar('${contact['name'] ?? widget.name}',
                online: online, size: 38, login: login, avatarId: '${contact['avatar'] ?? ''}'),
            const SizedBox(width: 12),
            Expanded(
              child: Column(crossAxisAlignment: CrossAxisAlignment.start, children: [
                Row(children: [
                  Flexible(child: Text('${contact['name'] ?? widget.name}', overflow: TextOverflow.ellipsis)),
                  if (contact['verified'] == true)
                    const Padding(
                        padding: EdgeInsets.only(left: 4), child: Icon(Icons.verified_user, size: 15, color: brandAccent)),
                ]),
                Text(sub, style: const TextStyle(fontSize: 12, color: brandMuted), overflow: TextOverflow.ellipsis),
              ]),
            ),
          ]),
        ),
        actions: [
          IconButton(
            icon: const Icon(Icons.call_outlined),
            tooltip: 'Позвонить',
            onPressed: contact['key_changed'] == true ? null : _call,
          ),
        ],
      ),
      body: Column(children: [
        if (contact['key_changed'] == true)
          MaterialBanner(
            backgroundColor: const Color(0xFF3B2A0B),
            leading: const Icon(Icons.warning_amber, color: Colors.amber),
            content: const Text('Ключ собеседника сменился. Отправка приостановлена, пока вы не примете новый ключ.'),
            actions: [
              TextButton(
                onPressed: () => Navigator.push(context, MaterialPageRoute(builder: (_) => ContactScreen(login: login))),
                child: const Text('Сверить код'),
              ),
              TextButton(onPressed: _acceptKey, child: const Text('Принять')),
            ],
          ),
        Expanded(
          child: loading
              ? const Center(child: CircularProgressIndicator())
              : msgs.isEmpty
                  ? Center(
                      child: Padding(
                        padding: const EdgeInsets.all(32),
                        child: Text(
                          saved
                              ? 'Здесь можно хранить заметки, файлы, ссылки и важные сообщения из переписки (пункт '
                                  '«В Избранное» в меню сообщения). Они видны только вам и хранятся только на ваших '
                                  'устройствах — на сервер не попадают.'
                              : 'Напишите первое сообщение',
                          textAlign: TextAlign.center,
                          style: const TextStyle(color: brandMuted),
                        ),
                      ),
                    )
                  : ListView.builder(
                      controller: scroll,
                      reverse: true,
                      padding: const EdgeInsets.symmetric(horizontal: 12, vertical: 8),
                      itemCount: msgs.length,
                      itemBuilder: (context, i) {
                        final idx = msgs.length - 1 - i;
                        final m = msgs[idx];
                        final prev = idx > 0 ? msgs[idx - 1] : null;
                        final ts = (m['ts'] as num?)?.toInt() ?? 0;
                        final newDay = prev == null || formatDay(ts) != formatDay((prev['ts'] as num?)?.toInt() ?? 0);
                        return Column(children: [
                          if (newDay)
                            Padding(
                              padding: const EdgeInsets.symmetric(vertical: 10),
                              child: Text(formatDay(ts), style: const TextStyle(color: brandMuted, fontSize: 12)),
                            ),
                          _Bubble(m: m, saved: saved, from: _from(m), onMenu: (at) => _menu(m, at)),
                        ]);
                      },
                    ),
        ),
        if (editing != null)
          Container(
            color: brandSurface,
            padding: const EdgeInsets.fromLTRB(16, 6, 4, 6),
            child: Row(children: [
              const Icon(Icons.edit, size: 18, color: brandAccent),
              const SizedBox(width: 10),
              Expanded(
                child: Text('Изменение: ${editing!['text']}', maxLines: 1, overflow: TextOverflow.ellipsis,
                    style: const TextStyle(color: brandMuted)),
              ),
              IconButton(
                icon: const Icon(Icons.close),
                onPressed: () => setState(() {
                  editing = null;
                  text.clear();
                }),
              ),
            ]),
          ),
        _input(),
        if (emoji)
          EmojiPicker(
            textEditingController: text,
            config: Config(
              height: 260,
              checkPlatformCompatibility: true,
              locale: const Locale('ru'),
              emojiViewConfig: EmojiViewConfig(
                backgroundColor: brandSurface,
                noRecents: const Text('Недавних пока нет', style: TextStyle(color: brandMuted)),
                emojiSizeMax: 28 * (foundation.defaultTargetPlatform == TargetPlatform.iOS ? 1.2 : 1.0),
              ),
              categoryViewConfig: const CategoryViewConfig(
                backgroundColor: brandSurface,
                indicatorColor: brandAccent,
                iconColorSelected: brandAccent,
              ),
              bottomActionBarConfig: const BottomActionBarConfig(enabled: false),
              searchViewConfig: const SearchViewConfig(backgroundColor: brandSurface),
            ),
          ),
      ]),
    );
  }

  /// Заголовок «Избранного»: без собеседника, звонка и состояния связи.
  PreferredSizeWidget _savedBar() => AppBar(
        titleSpacing: 0,
        title: const Row(children: [
          SavedAvatar(size: 38),
          SizedBox(width: 12),
          Expanded(
            child: Column(crossAxisAlignment: CrossAxisAlignment.start, children: [
              Text('Избранное'),
              Text('заметки для себя · на всех ваших устройствах',
                  style: TextStyle(fontSize: 12, color: brandMuted), overflow: TextOverflow.ellipsis),
            ]),
          ),
        ]),
      );

  /// «Избранное»: от кого сохранённое из переписки (своё — без подписи).
  String? _from(Map<String, dynamic> m) {
    if (!saved) return null;
    final s = '${m['sender'] ?? ''}';
    if (s.isEmpty || s == AppState.I.login) return null;
    return names[s] ?? s;
  }

  Widget _input() {
    // Цвет и под полосой жестов (её отступ — снаружи строки ввода), чтобы там не просвечивал узор.
    return ColoredBox(
      color: brandSurface,
      child: SafeArea(
        top: false,
        child: Container(
          color: brandSurface,
          padding: const EdgeInsets.symmetric(horizontal: 6, vertical: 6),
          child: Row(crossAxisAlignment: CrossAxisAlignment.end, children: [
            IconButton(
              tooltip: 'Смайлики',
              icon: Icon(emoji ? Icons.keyboard : Icons.emoji_emotions_outlined),
              onPressed: () {
                setState(() => emoji = !emoji);
                if (emoji) {
                  focus.unfocus();
                } else {
                  focus.requestFocus();
                }
              },
            ),
            IconButton(tooltip: 'Файл', icon: const Icon(Icons.attach_file), onPressed: _attach),
            Expanded(
              child: Focus(
                onKeyEvent: (node, ev) {
                  if (isDesktop &&
                      ev is KeyDownEvent &&
                      (ev.logicalKey == LogicalKeyboardKey.enter || ev.logicalKey == LogicalKeyboardKey.numpadEnter) &&
                      !HardwareKeyboard.instance.isShiftPressed) {
                    _send();
                    return KeyEventResult.handled;
                  }
                  return KeyEventResult.ignored;
                },
                child: TextField(
                  controller: text,
                  focusNode: focus,
                  minLines: 1,
                  maxLines: 6,
                  maxLength: 8000,
                  textCapitalization: TextCapitalization.sentences,
                  keyboardType: TextInputType.multiline,
                  onTap: () {
                    if (emoji) setState(() => emoji = false);
                  },
                  decoration: InputDecoration(
                    hintText: saved ? 'Заметка' : 'Сообщение',
                    counterText: '',
                    isDense: true,
                    contentPadding: EdgeInsets.symmetric(horizontal: 14, vertical: 12),
                  ),
                ),
              ),
            ),
            IconButton(
              tooltip: 'Отправить',
              icon: Icon(editing != null ? Icons.check : Icons.send, color: brandAccent),
              onPressed: _send,
            ),
          ]),
        ),
      ),
    );
  }
}

/// «Отпустите, чтобы отправить»: поверх чата, пока над окном держат файлы. Щелчков не перехватывает.
class _DropHint extends StatelessWidget {
  const _DropHint({required this.to});

  /// Кому (имя собеседника); null — в Избранное.
  final String? to;

  @override
  Widget build(BuildContext context) {
    return Positioned.fill(
      child: IgnorePointer(
        child: ColoredBox(
          color: brandBg.withValues(alpha: 0.82),
          child: Padding(
            padding: const EdgeInsets.all(24),
            child: DecoratedBox(
              decoration: BoxDecoration(
                borderRadius: BorderRadius.circular(18),
                border: Border.all(color: brandAccent, width: 2),
                color: brandAccent.withValues(alpha: 0.06),
              ),
              child: Center(
                child: Column(mainAxisSize: MainAxisSize.min, children: [
                  const Icon(Icons.file_upload_outlined, size: 56, color: brandAccent),
                  const SizedBox(height: 14),
                  const Text('Отпустите, чтобы отправить',
                      style: TextStyle(fontSize: 20, fontWeight: FontWeight.w600, color: Colors.white)),
                  const SizedBox(height: 6),
                  Text(to == null ? 'файлы попадут в Избранное' : 'файлы для $to',
                      textAlign: TextAlign.center, style: const TextStyle(color: brandMuted)),
                ]),
              ),
            ),
          ),
        ),
      ),
    );
  }
}

class _Bubble extends StatelessWidget {
  const _Bubble({required this.m, required this.onMenu, this.saved = false, this.from});
  final Map<String, dynamic> m;
  final void Function(Offset? at) onMenu;
  /// В «Избранном» нет отметок о доставке.
  final bool saved;
  /// Сохранено из переписки — чьё это сообщение.
  final String? from;

  @override
  Widget build(BuildContext context) {
    final mine = m['outgoing'] == true;
    final ts = (m['ts'] as num?)?.toInt() ?? 0;
    final maxW = MediaQuery.sizeOf(context).width * (isDesktop ? 0.6 : 0.8);
    final meta = Row(mainAxisSize: MainAxisSize.min, children: [
      if (m['edited'] == true) const Text('изменено · ', style: TextStyle(fontSize: 11, color: brandMuted)),
      Text(formatClock(ts), style: const TextStyle(fontSize: 11, color: brandMuted)),
      if (mine && !saved && m['kind'] != 'call') ...[const SizedBox(width: 4), statusIcon('${m['status']}', size: 14)],
    ]);
    final body = switch (m['kind']) {
      'file' => _FileBody(f: (m['file'] as Map).cast<String, dynamic>(), mine: mine),
      'call' => _CallBody(c: ((m['call'] as Map?) ?? const {}).cast<String, dynamic>(), mine: mine),
      _ => Text('${m['text']}', style: const TextStyle(fontSize: 15, height: 1.3)),
    };
    return Align(
      alignment: mine ? Alignment.centerRight : Alignment.centerLeft,
      child: GestureDetector(
        onLongPress: () => onMenu(null),
        onSecondaryTapDown: (d) => onMenu(d.globalPosition),
        child: Tooltip(
          message: mine && !saved ? statusText('${m['status']}') : '',
          waitDuration: const Duration(milliseconds: 800),
          child: Container(
            constraints: BoxConstraints(maxWidth: maxW),
            margin: const EdgeInsets.symmetric(vertical: 2),
            padding: const EdgeInsets.fromLTRB(12, 8, 10, 6),
            decoration: BoxDecoration(
              color: mine ? const Color(0xFF0E3A52) : brandCard,
              borderRadius: BorderRadius.only(
                topLeft: const Radius.circular(16),
                topRight: const Radius.circular(16),
                bottomLeft: Radius.circular(mine ? 16 : 4),
                bottomRight: Radius.circular(mine ? 4 : 16),
              ),
            ),
            child: Column(crossAxisAlignment: CrossAxisAlignment.end, mainAxisSize: MainAxisSize.min, children: [
              if (from != null)
                Align(
                  alignment: Alignment.centerLeft,
                  child: Padding(
                    padding: const EdgeInsets.only(bottom: 2),
                    child: Text('от $from',
                        style: const TextStyle(fontSize: 12, color: brandAccent, fontWeight: FontWeight.w600)),
                  ),
                ),
              Align(alignment: Alignment.centerLeft, child: body),
              const SizedBox(height: 2),
              meta,
            ]),
          ),
        ),
      ),
    );
  }
}

/// Запись о звонке в переписке.
class _CallBody extends StatelessWidget {
  const _CallBody({required this.c, required this.mine});
  final Map<String, dynamic> c;
  final bool mine;

  @override
  Widget build(BuildContext context) {
    final result = '${c['result']}';
    final answered = result == 'answered';
    final bad = result == 'missed' || (!mine && result == 'declined');
    final secs = (c['seconds'] as num?)?.toInt() ?? 0;
    final icon = answered ? (mine ? Icons.call_made : Icons.call_received) : (mine ? Icons.call_made : Icons.call_missed);
    return Row(mainAxisSize: MainAxisSize.min, children: [
      Icon(icon, size: 18, color: bad ? Colors.redAccent : brandAccent),
      const SizedBox(width: 8),
      Flexible(
        child: Text(
          answered ? '${callResultText(result, mine)} · ${callDuration(secs)}' : callResultText(result, mine),
          style: TextStyle(fontSize: 15, color: bad ? Colors.redAccent : null),
        ),
      ),
    ]);
  }
}

IconData _fileIcon(String name) {
  final ext = name.contains('.') ? name.split('.').last.toLowerCase() : '';
  if (_imageExt.contains(ext)) return Icons.image_outlined;
  if (['mp4', 'mov', 'mkv', 'webm', 'avi'].contains(ext)) return Icons.movie_outlined;
  if (['mp3', 'ogg', 'opus', 'm4a', 'wav', 'flac'].contains(ext)) return Icons.audiotrack_outlined;
  if (['zip', '7z', 'rar', 'tar', 'gz'].contains(ext)) return Icons.folder_zip_outlined;
  if (['pdf', 'doc', 'docx', 'txt', 'odt', 'rtf', 'md'].contains(ext)) return Icons.description_outlined;
  return Icons.insert_drive_file_outlined;
}

class _FileBody extends StatelessWidget {
  const _FileBody({required this.f, required this.mine});
  final Map<String, dynamic> f;
  final bool mine;

  /// «Избранное»: где копии и что можно сделать.
  String _savedState(String s) {
    final n = (f['holders'] as num?)?.toInt() ?? 0;
    final online = (f['holders_online'] as num?)?.toInt() ?? 0;
    final where = n == 0
        ? ''
        : 'ещё на ${n == 1 ? 'одном' : '$n'} ${n == 1 ? 'вашем устройстве' : 'ваших устройствах'}'
            '${online == 0 ? ' (не в сети)' : ''}';
    return switch (s) {
      'done' => n == 0 ? 'на этом устройстве (единственная копия)' : 'на этом устройстве, $where',
      'accepted' => f['source_connected'] == true
          ? 'запрашиваю у вашего устройства с копией…'
          : f['source_online'] == true
              ? 'соединяюсь с вашим устройством с копией…'
              : 'скачается, когда ваше устройство с копией будет в сети',
      'transferring' => 'скачивается с вашего устройства',
      'failed' => 'не скачался: ${f['error']}',
      _ => n == 0
          ? 'копий не осталось ни на одном вашем устройстве'
          : 'здесь копии нет — она ${where.replaceFirst('ещё ', '')}',
    };
  }

  String _state(String s) {
    if (f['saved'] == true) return _savedState(s);
    if (mine) {
      return switch (s) {
        'offered' => 'ждёт, пока собеседник примет',
        'accepted' => 'пауза — продолжится, когда будет связь',
        'transferring' => 'отправляется',
        'done' => 'доставлен',
        'rejected' => 'собеседник отказался',
        'cancelled' => 'отменено',
        'failed' => 'ошибка: ${f['error']}',
        _ => 'отправлен с другого вашего устройства',
      };
    }
    return switch (s) {
      'offered' => 'нажмите «Принять», чтобы скачать',
      'accepted' => 'ждёт, когда отправитель будет в сети',
      'transferring' => 'загружается',
      'done' => 'сохранён',
      'rejected' => 'вы отказались',
      'cancelled' => 'отменено${'${f['error'] ?? ''}'.isEmpty ? '' : ': ${f['error']}'}',
      'failed' => 'ошибка: ${f['error']}',
      _ => 'доступен на другом вашем устройстве',
    };
  }

  @override
  Widget build(BuildContext context) {
    final name = '${f['name'] ?? 'файл'}';
    final size = (f['size'] as num?)?.toInt() ?? 0;
    final bytes = (f['bytes'] as num?)?.toInt() ?? 0;
    final state = '${f['state']}';
    final path = '${f['path'] ?? ''}';
    final moving = state == 'transferring' || (state == 'accepted' && bytes > 0);
    return SizedBox(
      width: 280,
      child: Column(crossAxisAlignment: CrossAxisAlignment.start, mainAxisSize: MainAxisSize.min, children: [
        Row(children: [
          Icon(_fileIcon(name), size: 34, color: brandAccent),
          const SizedBox(width: 10),
          Expanded(
            child: Column(crossAxisAlignment: CrossAxisAlignment.start, children: [
              Text(name, maxLines: 2, overflow: TextOverflow.ellipsis, style: const TextStyle(fontWeight: FontWeight.w600)),
              Text(
                moving ? '${formatSize(bytes)} из ${formatSize(size)}' : formatSize(size),
                style: const TextStyle(fontSize: 12, color: brandMuted),
              ),
            ]),
          ),
        ]),
        if (moving) ...[
          const SizedBox(height: 6),
          LinearProgressIndicator(value: size > 0 ? bytes / size : null, minHeight: 3),
        ],
        const SizedBox(height: 4),
        Text(_state(state), style: const TextStyle(fontSize: 12, color: brandMuted)),
        if (f['saved'] == true)
          Row(children: [
            if (state == 'done') ...[
              TextButton(onPressed: () => openSavedFile('${f['id']}'), child: const Text('Открыть')),
              TextButton(onPressed: () => saveSavedFile('${f['id']}'), child: const Text('Сохранить')),
            ] else if (state == 'accepted' || state == 'transferring')
              TextButton(
                onPressed: () => guard(() => Engine.I.req('files.cancel', {'id': f['id']})),
                child: const Text('Отменить'),
              )
            else if (((f['holders'] as num?)?.toInt() ?? 0) > 0)
              TextButton(
                onPressed: () => guard(() => Engine.I.req('files.accept', {'id': f['id']})),
                child: Text(state == 'failed' ? 'Повторить' : 'Скачать'),
              ),
          ])
        else if (!mine && (state == 'offered' || state == 'failed'))
          Row(children: [
            TextButton(
              onPressed: () => guard(() => Engine.I.req('files.accept', {'id': f['id']})),
              child: Text(state == 'failed' ? 'Повторить' : 'Принять'),
            ),
            if (state == 'offered')
              TextButton(
                onPressed: () => guard(() => Engine.I.req('files.reject', {'id': f['id']})),
                child: const Text('Отказаться'),
              ),
          ]),
        if (state == 'done' && path.isNotEmpty)
          Row(children: [
            TextButton(onPressed: () => guard(() => openFile(path, '')), child: const Text('Открыть')),
            if (isDesktop) TextButton(onPressed: () => guard(() => openFolder(path)), child: const Text('В папке')),
          ]),
      ]),
    );
  }
}

// ---------- файлы «Избранного» ----------
// Копия хранится зашифрованной; открыть или сохранить — значит расшифровать её (ядро ответит событием).

Future<String> _exportSaved(String id, String purpose) async {
  final done = Engine.I.events
      .firstWhere((v) => (v['e'] == 'file.exported' || v['e'] == 'file.error') && v['id'] == id)
      .timeout(const Duration(minutes: 10));
  await Engine.I.req('files.export', {'id': id, 'purpose': purpose});
  final v = await done;
  if (v['e'] == 'file.error') throw EngineError('error', '${v['message']}');
  return '${v['path']}';
}

/// Открыть приложением системы (расшифровывается во временную папку NetLyro, она чистится при запуске).
Future<void> openSavedFile(String id) async {
  await guard(() async {
    final p = await _exportSaved(id, 'open');
    await openFile(p, '');
  });
}

/// Расшифровать в папку загрузок.
Future<void> saveSavedFile(String id) async {
  await guard(() async {
    final p = await _exportSaved(id, 'save');
    toast('Сохранено: $p');
    if (isDesktop) await openFolder(p);
  });
}

/// Убрать копию с этого устройства (запись и копии на других своих устройствах остаются).
Future<void> dropSavedFile(BuildContext context, String id) async {
  try {
    await Engine.I.req('files.drop_local', {'id': id});
    toast('Копия убрана с этого устройства');
  } on EngineError catch (e) {
    if (!e.message.contains('единственная')) {
      toast(e.message);
      return;
    }
    if (!context.mounted) return;
    final ok = await confirm(context, 'Это единственная копия',
        'Файла нет на других ваших устройствах — после удаления он пропадёт совсем. Удалить?',
        ok: 'Удалить', danger: true);
    if (ok) await guard(() => Engine.I.req('files.drop_local', {'id': id, 'force': true}));
  }
}
