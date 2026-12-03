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

  String _preview(Map<String, dynamic>? m) {
    if (m == null) return 'Нет сообщений';
    final mine = m['outgoing'] == true ? 'Вы: ' : '';
    if (m['kind'] == 'file') return '$mine📎 ${m['file']?['name'] ?? 'файл'}';
    if (m['kind'] == 'call') {
      final c = (m['call'] as Map?) ?? const {};
      return '📞 ${callResultText('${c['result']}', m['outgoing'] == true)}';
    }
    return '$mine${'${m['text'] ?? ''}'.replaceAll('\n', ' ')}';
  }

  @override
  Widget build(BuildContext context) {
    return Scaffold(
      appBar: AppBar(title: const Text('Чаты')),
      floatingActionButton: FloatingActionButton(
        tooltip: 'Новый собеседник',
        onPressed: () => addContactDialog(context),
        child: const Icon(Icons.edit_outlined),
      ),
      body: !loaded
          ? const Center(child: CircularProgressIndicator())
          : chats.isEmpty
              ? const _Empty()
              : ListView.builder(
                  itemCount: chats.length,
                  itemBuilder: (context, i) {
                    final c = chats[i];
                    final last = (c['last'] as Map?)?.cast<String, dynamic>();
                    final unread = (c['unread'] as num?)?.toInt() ?? 0;
                    return ListTile(
                      leading: Avatar('${c['name']}', online: c['online'] == true),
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
