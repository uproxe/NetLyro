// Список чатов.

import 'package:flutter/material.dart';

import '../core/bridge.dart';
import '../core/calls.dart';
import 'chat.dart';
import 'common.dart';
import 'contacts.dart';

class ChatsPage extends StatefulWidget {
  const ChatsPage({super.key});

  @override
  State<ChatsPage> createState() => _ChatsPageState();
}

class _ChatsPageState extends State<ChatsPage> with EngineEvents {
  List<Map<String, dynamic>> chats = [];
  bool loaded = false;
  late final Debounced reload = Debounced(_load);

  @override
  void initState() {
    super.initState();
    _load();
    for (final e in ['chats', 'contacts', 'presence', 'state', 'deleted']) {
      listen(e, (_) => reload());
    }
    listen('message', (_) => reload());
  }

  @override
  void dispose() {
    reload.cancel();
    super.dispose();
  }

  Future<void> _load() async {
    try {
      final c = await Engine.I.reqList('chats.list');
      if (mounted) {
        setState(() {
          chats = c;
          loaded = true;
        });
      }
    } catch (_) {}
  }

  String _preview(Map<String, dynamic>? m, {bool saved = false}) {
    if (m == null) return saved ? 'Заметки для себя — видны только на ваших устройствах' : 'Нет сообщений';
    final mine = m['outgoing'] == true && !saved ? 'Вы: ' : '';
    if (m['kind'] == 'file') return '$mine📎 ${m['file']?['name'] ?? 'файл'}';
    if (m['kind'] == 'call') {
      final c = (m['call'] as Map?) ?? const {};
      return '📞 ${callResultText('${c['result']}', m['outgoing'] == true)}';
    }
    return '$mine${'${m['text'] ?? ''}'.replaceAll('\n', ' ')}';
  }

  @override
  Widget build(BuildContext context) {
    // Фон: тёмно-синий переход и бесшовный узор из мелких значков на тему общения (assets/pattern.png —
    // плитка 360×360 при плотности ×3, перерисовывается client/tool/pattern.py).
    return DecoratedBox(
      decoration: const BoxDecoration(
        gradient: LinearGradient(
          begin: Alignment.topLeft,
          end: Alignment(0.35, 1),
          colors: [Color(0xFF10224A), Color(0xFF0C1834), Color(0xFF0A1226)],
          stops: [0, 0.55, 1],
        ),
        image: DecorationImage(image: AssetImage('assets/pattern.png'), repeat: ImageRepeat.repeat, scale: 3),
      ),
      child: _page(context),
    );
  }

  Widget _page(BuildContext context) {
    return Scaffold(
      backgroundColor: Colors.transparent,
      appBar: AppBar(
        title: const Text('Чаты'),
        backgroundColor: Colors.transparent,
        scrolledUnderElevation: 0,
      ),
      floatingActionButton: FloatingActionButton(
        tooltip: 'Новый собеседник',
        onPressed: () => addContactDialog(context),
        child: const Icon(Icons.edit_outlined),
      ),
      body: !loaded
          ? const Center(child: CircularProgressIndicator())
          : ListView.builder(
              // Собеседников нет — под «Избранным» подсказка, как их добавить.
              itemCount: chats.length + (chats.every((c) => c['saved'] == true) ? 1 : 0),
              itemBuilder: (context, i) {
                if (i >= chats.length) return const _Empty();
                final c = chats[i];
                final last = (c['last'] as Map?)?.cast<String, dynamic>();
                if (c['saved'] == true) return _saved(last);
                final unread = (c['unread'] as num?)?.toInt() ?? 0;
                return ListTile(
                  leading: Avatar('${c['name']}', online: c['online'] == true, login: '${c['login']}', avatarId: '${c['avatar'] ?? ''}'),
                  title: Row(children: [
                    Flexible(child: Text('${c['name']}', overflow: TextOverflow.ellipsis)),
                    if (c['verified'] == true)
                      const Padding(
                        padding: EdgeInsets.only(left: 4),
                        child: Icon(Icons.verified_user, size: 14, color: brandAccent),
                      ),
                    if (c['key_changed'] == true)
                      const Padding(
                        padding: EdgeInsets.only(left: 4),
                        child: Icon(Icons.warning_amber, size: 16, color: Colors.amber),
                      ),
                  ]),
                  subtitle: Row(children: [
                    if (last != null && last['outgoing'] == true && last['kind'] == 'text')
                      Padding(padding: const EdgeInsets.only(right: 4), child: statusIcon('${last['status']}', size: 14)),
                    Expanded(
                      child: Text(_preview(last), maxLines: 1, overflow: TextOverflow.ellipsis,
                          style: const TextStyle(color: brandMuted)),
                    ),
                  ]),
                  trailing: Column(
                    mainAxisAlignment: MainAxisAlignment.center,
                    crossAxisAlignment: CrossAxisAlignment.end,
                    children: [
                      Text(formatTime((last?['ts'] as num?)?.toInt() ?? 0),
                          style: const TextStyle(color: brandMuted, fontSize: 12)),
                      const SizedBox(height: 4),
                      if (unread > 0)
                        Container(
                          padding: const EdgeInsets.symmetric(horizontal: 7, vertical: 2),
                          decoration: BoxDecoration(color: brandAccent, borderRadius: BorderRadius.circular(10)),
                          child: Text('$unread',
                              style: const TextStyle(color: brandBg, fontSize: 12, fontWeight: FontWeight.w600)),
                        ),
                    ],
                  ),
                  onTap: () => Navigator.push(
                    context,
                    MaterialPageRoute(builder: (_) => ChatScreen(login: '${c['login']}', name: '${c['name']}')),
                  ),
                );
              },
            ),
    );
  }

  /// «Избранное» — всегда первым.
  Widget _saved(Map<String, dynamic>? last) => ListTile(
        leading: const SavedAvatar(),
        title: const Text('Избранное'),
        subtitle: Text(_preview(last, saved: true),
            maxLines: 1, overflow: TextOverflow.ellipsis, style: const TextStyle(color: brandMuted)),
        trailing: last == null
            ? null
            : Text(formatTime((last['ts'] as num?)?.toInt() ?? 0),
                style: const TextStyle(color: brandMuted, fontSize: 12)),
        onTap: () => Navigator.push(
          context,
          MaterialPageRoute(builder: (_) => const ChatScreen(login: savedChat, name: 'Избранное')),
        ),
      );
}

class _Empty extends StatelessWidget {
  const _Empty();

  @override
  Widget build(BuildContext context) => const Center(
        child: Padding(
          padding: EdgeInsets.all(32),
          child: Column(mainAxisSize: MainAxisSize.min, children: [
            Icon(Icons.forum_outlined, size: 56, color: brandMuted),
            SizedBox(height: 16),
            Text('Пока нет переписки', style: TextStyle(fontSize: 18)),
            SizedBox(height: 8),
            Text(
              'Добавьте собеседника по логину или по его личной ссылке — кнопка внизу.',
              textAlign: TextAlign.center,
              style: TextStyle(color: brandMuted),
            ),
          ]),
        ),
      );
}
