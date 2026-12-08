// Контакты: список, добавление, защитный код и проверка собеседника.

import 'package:flutter/material.dart';
import 'package:flutter/services.dart';

import '../core/bridge.dart';
import 'chat.dart';
import 'common.dart';
import 'scan.dart';

/// Добавить собеседника по логину или по его личной ссылке (с ней он сразу считается проверенным).
Future<void> addContactDialog(BuildContext context) async {
  final c = TextEditingController();
  final r = await showDialog<String>(
    context: context,
    builder: (ctx) => AlertDialog(
      title: const Text('Новый собеседник'),
      content: Column(mainAxisSize: MainAxisSize.min, children: [
        TextField(
          controller: c,
          autofocus: true,
          decoration: InputDecoration(
            labelText: 'Логин или личная ссылка',
            hintText: 'anna или netlyro://contact?…',
            suffixIcon: ScanOrPaste(
              hint: 'Наведите камеру на QR-код личной ссылки собеседника',
              onText: (t) => Navigator.pop(ctx, t),
              onPaste: () async {
                final d = await Clipboard.getData('text/plain');
                if (d?.text != null) c.text = d!.text!.trim();
              },
            ),
          ),
          onSubmitted: (v) => Navigator.pop(ctx, v),
        ),
        const SizedBox(height: 12),
        const Text(
          'Личная ссылка содержит ключ собеседника: если сервер попробует подменить ключ, это будет видно сразу.',
          style: TextStyle(color: brandMuted, fontSize: 12),
        ),
      ]),
      actions: [
        TextButton(onPressed: () => Navigator.pop(ctx), child: const Text('Отмена')),
        FilledButton(onPressed: () => Navigator.pop(ctx, c.text), child: const Text('Добавить')),
      ],
    ),
  );
  if (r == null || r.trim().isEmpty) return;
  final v = r.trim();
  final body = v.startsWith('netlyro://') ? {'url': v} : {'login': v};
  final added = await guard(() => Engine.I.reqMap('contacts.add', body));
  if (added == null || !context.mounted) return;
  Navigator.push(
    context,
    MaterialPageRoute(builder: (_) => ChatScreen(login: '${added['login']}', name: '${added['name']}')),
  );
}

class ContactsPage extends StatefulWidget {
  const ContactsPage({super.key});

  @override
  State<ContactsPage> createState() => _ContactsPageState();
}

class _ContactsPageState extends State<ContactsPage> with EngineEvents {
  List<Map<String, dynamic>> contacts = [];
  String filter = '';
  late final Debounced reload = Debounced(_load);

  @override
  void initState() {
    super.initState();
    _load();
    for (final e in ['contacts', 'presence', 'state']) {
      listen(e, (_) => reload());
    }
  }

  @override
  void dispose() {
    reload.cancel();
    super.dispose();
  }

  Future<void> _load() async {
    try {
      final c = await Engine.I.reqList('contacts.list');
      if (mounted) setState(() => contacts = c);
    } catch (_) {}
  }

  @override
  Widget build(BuildContext context) {
    final f = filter.toLowerCase();
    final shown = contacts
        .where((c) => f.isEmpty || '${c['name']}'.toLowerCase().contains(f) || '${c['login']}'.contains(f))
        .toList();
    return Scaffold(
      appBar: AppBar(title: const Text('Контакты')),
      floatingActionButton: FloatingActionButton(
        tooltip: 'Добавить',
        onPressed: () => addContactDialog(context),
        child: const Icon(Icons.person_add_alt_1),
      ),
      body: Column(children: [
        if (contacts.length > 6)
          Padding(
            padding: const EdgeInsets.fromLTRB(12, 4, 12, 8),
            child: TextField(
              decoration: const InputDecoration(prefixIcon: Icon(Icons.search), hintText: 'Поиск', isDense: true),
              onChanged: (v) => setState(() => filter = v),
            ),
          ),
        Expanded(
          child: contacts.isEmpty
              ? const Center(
                  child: Padding(
                    padding: EdgeInsets.all(32),
                    child: Text('Контактов пока нет. Добавьте собеседника по логину или по его личной ссылке.',
                        textAlign: TextAlign.center, style: TextStyle(color: brandMuted)),
                  ),
                )
              : ListView(children: [
                  for (final c in shown)
                    ListTile(
                      leading: Avatar('${c['name']}', online: c['online'] == true, login: '${c['login']}', avatarId: '${c['avatar'] ?? ''}'),
                      title: Text('${c['name']}'),
                      subtitle: Text(
                        '@${c['login']}${c['verified'] == true ? ' · проверен' : ''}'
                        '${c['key_changed'] == true ? ' · ключ сменился!' : ''}',
                        style: TextStyle(color: c['key_changed'] == true ? Colors.amber : brandMuted),
                      ),
                      trailing: IconButton(
                        tooltip: 'Написать',
                        icon: const Icon(Icons.chat_bubble_outline),
                        onPressed: () => Navigator.push(
                          context,
                          MaterialPageRoute(builder: (_) => ChatScreen(login: '${c['login']}', name: '${c['name']}')),
                        ),
                      ),
                      onTap: () => Navigator.push(
                        context,
                        MaterialPageRoute(builder: (_) => ContactScreen(login: '${c['login']}')),
                      ),
                    ),
                ]),
        ),
      ]),
    );
  }
}

/// Карточка собеседника: защитный код, проверка, переименование, удаление.
class ContactScreen extends StatefulWidget {
  const ContactScreen({super.key, required this.login});
  final String login;

  @override
  State<ContactScreen> createState() => _ContactScreenState();
}

class _ContactScreenState extends State<ContactScreen> with EngineEvents {
  Map<String, dynamic> c = {};
  Map<String, dynamic> safety = {};

  @override
  void initState() {
    super.initState();
    _load();
    listen('contacts', (_) => _load());
  }

  Future<void> _load() async {
    try {
      final all = await Engine.I.reqList('contacts.list');
      final x = all.firstWhere((e) => e['login'] == widget.login, orElse: () => {});
      final s = x.isEmpty ? <String, dynamic>{} : await Engine.I.reqMap('contacts.safety', {'login': widget.login});
      if (mounted) {
        setState(() {
          c = x;
          safety = s;
        });
      }
    } catch (e) {
      showError(e);
    }
  }

  Future<void> _rename() async {
    final n = await askText(context, 'Имя контакта', initial: '${c['name']}');
    if (n == null) return;
    await guard(() => Engine.I.req('contacts.rename', {'login': widget.login, 'name': n}));
  }

  Future<void> _verify() async {
    final ok = await confirm(
      context,
      'Код совпал?',
      'Отмечайте собеседника проверенным, только если сверили все 60 цифр лично, по видеосвязи или по '
          'телефону: у вас и у него код должен быть одинаковым.',
      ok: 'Совпал',
    );
    if (ok) await guard(() => Engine.I.req('contacts.verify', {'login': widget.login}));
  }

  Future<void> _acceptKey() async {
    final ok = await confirm(
      context,
      'Принять новый ключ?',
      'Ключ аккаунта собеседника сменился. Так бывает, если он сбросил аккаунт, — но так же выглядела бы '
          'и подмена ключа сервером. Сначала сверьте новый защитный код.',
      ok: 'Принять',
      danger: true,
    );
    if (ok) await guard(() => Engine.I.req('contacts.accept_key', {'login': widget.login}));
  }

  Future<void> _remove() async {
    var clear = false;
    final ok = await showDialog<bool>(
      context: context,
      builder: (ctx) => StatefulBuilder(
        builder: (ctx, set) => AlertDialog(
          title: const Text('Удалить контакт?'),
          content: Column(mainAxisSize: MainAxisSize.min, children: [
            const Text('Собеседник пропадёт из списка на всех ваших устройствах.'),
            CheckboxListTile(
              contentPadding: EdgeInsets.zero,
              value: clear,
              onChanged: (v) => set(() => clear = v == true),
              title: const Text('Удалить и переписку на этом устройстве'),
            ),
          ]),
          actions: [
            TextButton(onPressed: () => Navigator.pop(ctx, false), child: const Text('Отмена')),
            FilledButton(
              style: FilledButton.styleFrom(backgroundColor: Colors.redAccent),
              onPressed: () => Navigator.pop(ctx, true),
              child: const Text('Удалить'),
            ),
          ],
        ),
      ),
    );
    if (ok != true) return;
    final r = await guard(() => Engine.I.req('contacts.remove', {'login': widget.login, 'clear': clear}));
    if (r != null && mounted) Navigator.pop(context);
  }

  @override
  Widget build(BuildContext context) {
    final code = '${safety['formatted'] ?? ''}';
    final groups = code.split(RegExp(r'\s+')).where((g) => g.isNotEmpty).toList();
    return Scaffold(
      appBar: AppBar(title: Text('${c['name'] ?? widget.login}')),
      body: c.isEmpty
          ? const Center(child: CircularProgressIndicator())
          : ListView(padding: const EdgeInsets.all(16), children: [
              Center(
                  child: Avatar('${c['name']}',
                      online: c['online'] == true, size: 84, login: '${c['login']}', avatarId: '${c['avatar'] ?? ''}')),
              const SizedBox(height: 12),
              Center(child: Text('${c['name']}', style: Theme.of(context).textTheme.titleLarge)),
              Center(child: Text('@${c['login']}', style: const TextStyle(color: brandMuted))),
              const SizedBox(height: 8),
              Center(
                child: Text(
                  '${c['online'] == true ? 'в сети' : 'не в сети'} · '
                  '${c['devices']} ${plural((c['devices'] as num?)?.toInt() ?? 0, 'устройство', 'устройства', 'устройств')}',
                  style: const TextStyle(color: brandMuted),
                ),
              ),
              const SizedBox(height: 16),
              Row(mainAxisAlignment: MainAxisAlignment.center, children: [
                FilledButton.icon(
                  icon: const Icon(Icons.chat_bubble_outline),
                  label: const Text('Написать'),
                  onPressed: () => Navigator.push(
                    context,
                    MaterialPageRoute(builder: (_) => ChatScreen(login: widget.login, name: '${c['name']}')),
                  ),
                ),
                const SizedBox(width: 12),
                OutlinedButton.icon(icon: const Icon(Icons.edit), label: const Text('Имя'), onPressed: _rename),
              ]),
              if (c['key_changed'] == true) ...[
                const SizedBox(height: 16),
                Card(
                  color: const Color(0xFF3B2A0B),
                  child: Padding(
                    padding: const EdgeInsets.all(12),
                    child: Column(crossAxisAlignment: CrossAxisAlignment.start, children: [
                      const Text('Ключ аккаунта сменился', style: TextStyle(fontWeight: FontWeight.w600, color: Colors.amber)),
                      const SizedBox(height: 6),
                      const Text('Отправка сообщений приостановлена. Сверьте новый код с собеседником и примите ключ.'),
                      Align(
                        alignment: Alignment.centerRight,
                        child: TextButton(onPressed: _acceptKey, child: const Text('Принять новый ключ')),
                      ),
                    ]),
                  ),
                ),
              ],
              const SectionTitle('Защитный код'),
              Card(
                color: brandCard,
                child: Padding(
                  padding: const EdgeInsets.all(16),
                  child: Column(children: [
                    Wrap(
                      alignment: WrapAlignment.center,
                      spacing: 14,
                      runSpacing: 8,
                      children: [
                        for (final g in groups)
                          Text(g, style: const TextStyle(fontFamily: 'monospace', fontSize: 20, letterSpacing: 1.5)),
                      ],
                    ),
                    const SizedBox(height: 12),
                    const Text(
                      'Код одинаковый у вас и у собеседника, только если ключи не подменены. '
                      'Сверьте его при встрече или по телефону.',
                      textAlign: TextAlign.center,
                      style: TextStyle(color: brandMuted, fontSize: 13),
                    ),
                    const SizedBox(height: 12),
                    if (safety['verified'] == true)
                      const Row(mainAxisAlignment: MainAxisAlignment.center, children: [
                        Icon(Icons.verified_user, color: brandAccent),
                        SizedBox(width: 8),
                        Text('Собеседник проверен', style: TextStyle(color: brandAccent)),
                      ])
                    else
                      FilledButton.tonal(onPressed: _verify, child: const Text('Код совпал — отметить проверенным')),
                    TextButton(onPressed: () => copyText(code, 'Код скопирован'), child: const Text('Скопировать код')),
                  ]),
                ),
              ),
              const SizedBox(height: 24),
              TextButton.icon(
                style: TextButton.styleFrom(foregroundColor: Colors.redAccent),
                icon: const Icon(Icons.person_remove_outlined),
                label: const Text('Удалить контакт'),
                onPressed: _remove,
              ),
            ]),
    );
  }
}
