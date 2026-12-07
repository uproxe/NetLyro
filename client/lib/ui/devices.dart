// Свои устройства: список, отзыв, добавление нового (подтверждение на этом устройстве).

import 'package:flutter/material.dart';
import 'package:flutter/services.dart';

import '../core/bridge.dart';
import '../core/platform.dart';
import 'common.dart';
import 'home.dart';
import 'scan.dart';

class DevicesPage extends StatefulWidget {
  const DevicesPage({super.key});

  @override
  State<DevicesPage> createState() => _DevicesPageState();
}

class _DevicesPageState extends State<DevicesPage> with EngineEvents {
  List<Map<String, dynamic>> devices = [];
  String error = '';
  late final Debounced reload = Debounced(_load);

  @override
  void initState() {
    super.initState();
    _load();
    for (final e in ['devices', 'state', 'link.done']) {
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
      final d = await Engine.I.reqList('devices.list');
      if (mounted) {
        setState(() {
          devices = d;
          error = '';
        });
      }
    } catch (e) {
      if (mounted) setState(() => error = humanError(e));
    }
  }

  Future<void> _revoke(Map<String, dynamic> d) async {
    final ok = await confirm(
      context,
      'Отозвать «${d['name']}»?',
      'Устройство потеряет доступ к аккаунту и перестанет получать сообщения. '
          'Если оно потеряно или украдено — отзовите его и смените пароль.',
      ok: 'Отозвать',
      danger: true,
    );
    if (ok) await guard(() => Engine.I.req('devices.revoke', {'id': d['id']}));
  }

  String _seen(Map<String, dynamic> d) {
    if (d['current'] == true) return 'это устройство';
    if (d['online'] == true) return 'в сети';
    final t = (d['last_seen'] as num?)?.toInt() ?? 0;
    if (t <= 0) return 'не в сети';
    return 'был в сети ${formatTime(t * (t < 100000000000 ? 1000 : 1))}';
  }

  @override
  Widget build(BuildContext context) {
    return Scaffold(
      appBar: AppBar(title: const Text('Устройства')),
      floatingActionButton: FloatingActionButton.extended(
        icon: const Icon(Icons.add),
        label: const Text('Добавить устройство'),
        onPressed: () => Navigator.push(context, MaterialPageRoute(builder: (_) => const AddDeviceScreen())),
      ),
      body: ListenableBuilder(
        listenable: AppState.I,
        builder: (context, _) => ListView(padding: const EdgeInsets.only(bottom: 96), children: [
          for (final r in AppState.I.linkRequests.values)
            Card(
              color: const Color(0xFF0E3A52),
              margin: const EdgeInsets.all(12),
              child: ListTile(
                leading: const Icon(Icons.phonelink_lock, color: brandAccent),
                title: Text('Запрос: «${r['name']}» (${platformTitle('${r['platform']}')})'),
                subtitle: const Text('Новое устройство просит доступ к аккаунту'),
                trailing: FilledButton(
                  onPressed: () => Navigator.push(
                    context,
                    MaterialPageRoute(builder: (_) => AddDeviceScreen(linkId: '${r['link_id']}')),
                  ),
                  child: const Text('Открыть'),
                ),
              ),
            ),
          if (error.isNotEmpty) Padding(padding: const EdgeInsets.all(16), child: Text(error)),
          for (final d in devices)
            ListTile(
              leading: Icon(
                d['platform'] == 'android' || d['platform'] == 'ios' ? Icons.smartphone : Icons.computer,
                color: d['online'] == true || d['current'] == true ? brandAccent : brandMuted,
              ),
              title: Text('${d['name']}'),
              subtitle: Text('${platformTitle('${d['platform']}')} · ${_seen(d)}'
                  '${d['trusted'] == true ? '' : ' · не в подписанном списке'}'),
              trailing: d['current'] == true
                  ? null
                  : IconButton(
                      tooltip: 'Отозвать',
                      icon: const Icon(Icons.link_off),
                      onPressed: () => _revoke(d),
                    ),
            ),
          const Padding(
            padding: EdgeInsets.all(16),
            child: Text(
              'Список устройств подписан ключом аккаунта, который есть только на ваших устройствах: '
              'сервер не может тайно добавить устройство. Переписка между вашими устройствами '
              'синхронизируется напрямую, когда они в сети одновременно.',
              style: TextStyle(color: brandMuted, fontSize: 12),
            ),
          ),
        ]),
      ),
    );
  }
}

/// Добавление нового устройства: код с его экрана → две цифры → подтверждение.
class AddDeviceScreen extends StatefulWidget {
  const AddDeviceScreen({super.key, this.linkId});
  final String? linkId;

  @override
  State<AddDeviceScreen> createState() => _AddDeviceScreenState();
}

class _AddDeviceScreenState extends State<AddDeviceScreen> with EngineEvents {
  final code = TextEditingController();
  String? linkId;
  String check = '';
  String phase = 'code'; // code, check, confirm, sending, done
  String name = '';
  String error = '';

  @override
  void initState() {
    super.initState();
    linkId = widget.linkId;
    listen('link.confirm', (v) {
      if (v['link_id'] != linkId) return;
      setState(() {
        name = '${v['name']}';
        phase = 'confirm';
      });
    });
    listen('link.done', (v) {
      if (v['link_id'] == linkId) setState(() => phase = 'done');
    });
    listen('link.error', (v) {
      if (v['link_id'] == null || v['link_id'] == linkId) {
        setState(() {
          error = '${v['message']}';
          phase = 'code';
        });
      }
    });
    listen('link.cancelled', (v) {
      if (v['link_id'] == linkId && phase != 'done') {
        setState(() {
          error = 'Запрос отменён или истёк.';
          phase = 'code';
        });
      }
    });
  }

  Future<void> _accept() async {
    final c = code.text.trim();
    if (c.isEmpty) return;
    final requests = AppState.I.linkRequests.keys.toList();
    var id = linkId ?? '';
    if (id.isEmpty && !c.startsWith('netlyro-link:') && requests.length == 1) id = requests.first;
    if (id.isEmpty && !c.startsWith('netlyro-link:')) {
      setState(() => error = requests.isEmpty
          ? 'Запроса от нового устройства нет. Начните добавление на нём и дождитесь кода.'
          : 'Несколько запросов — откройте нужный из списка устройств.');
      return;
    }
    setState(() => error = '');
    try {
      final r = await Engine.I.reqMap('link.accept', {'link_id': id, 'code': c});
      setState(() {
        linkId = '${r['link_id']}';
        check = '${r['check_code']}';
        phase = 'check';
      });
    } catch (e) {
      setState(() => error = humanError(e));
    }
  }

  Future<void> _approve() async {
    setState(() => phase = 'sending');
    try {
      await Engine.I.req('link.approve', {'link_id': linkId});
    } catch (e) {
      setState(() {
        error = humanError(e);
        phase = 'confirm';
      });
    }
  }

  Future<void> _reject() async {
    if (linkId != null) await guard(() => Engine.I.req('link.reject', {'link_id': linkId}));
    if (mounted) Navigator.pop(context);
  }

  @override
  Widget build(BuildContext context) {
    final req = linkId == null ? null : AppState.I.linkRequests[linkId];
    return Scaffold(
      appBar: AppBar(title: const Text('Добавить устройство')),
      body: Center(
        child: ConstrainedBox(
          constraints: const BoxConstraints(maxWidth: 480),
          child: ListView(padding: const EdgeInsets.all(20), children: [
            if (phase == 'code') ...[
              Text(req != null
                  ? 'Новое устройство: «${req['name']}» (${platformTitle('${req['platform']}')}).'
                  : 'На новом устройстве выберите «У меня уже есть аккаунт», войдите — и оно покажет код.'),
              const SizedBox(height: 12),
              Text('Введите код с экрана нового устройства (52 знака, можно без дефисов) или '
                  '${canScanWithCamera ? 'отсканируйте его QR-код' : 'откройте снимок его QR-кода'}.'),
              const SizedBox(height: 16),
              TextField(
                controller: code,
                autofocus: true,
                minLines: 2,
                maxLines: 3,
                style: const TextStyle(fontFamily: 'monospace', letterSpacing: 1),
                decoration: InputDecoration(
                  labelText: 'Код нового устройства',
                  suffixIcon: ScanOrPaste(
                    hint: 'Наведите камеру на QR-код с экрана нового устройства',
                    onText: (t) {
                      code.text = t;
                      _accept();
                    },
                    onPaste: () async {
                      final d = await Clipboard.getData('text/plain');
                      if (d?.text != null) code.text = d!.text!.trim();
                    },
                  ),
                ),
              ),
              const SizedBox(height: 16),
              FilledButton(onPressed: _accept, child: const Text('Дальше')),
              if (req != null) TextButton(onPressed: _reject, child: const Text('Это не я — отклонить')),
            ],
            if (phase == 'check') ...[
              const Text('Введите эти цифры на новом устройстве:'),
              const SizedBox(height: 20),
              Center(
                child: Text(check,
                    style: const TextStyle(fontSize: 56, fontWeight: FontWeight.w700, letterSpacing: 12, color: brandAccent)),
              ),
              const SizedBox(height: 20),
              const Center(child: CircularProgressIndicator()),
              const SizedBox(height: 12),
              const Text('Жду подтверждения с нового устройства…', textAlign: TextAlign.center),
            ],
            if (phase == 'confirm') ...[
              const Icon(Icons.phonelink_lock, size: 56, color: brandAccent),
              const SizedBox(height: 16),
              Text('Добавить «$name»?', textAlign: TextAlign.center, style: Theme.of(context).textTheme.titleLarge),
              const SizedBox(height: 8),
              const Text(
                'Устройство получит ключ аккаунта и список контактов, а история переписки придёт с ваших '
                'устройств напрямую. Добавляйте только своё устройство.',
                textAlign: TextAlign.center,
                style: TextStyle(color: brandMuted),
              ),
              const SizedBox(height: 20),
              FilledButton(onPressed: _approve, child: const Text('Добавить')),
              TextButton(onPressed: _reject, child: const Text('Отклонить')),
            ],
            if (phase == 'sending') ...[
              const SizedBox(height: 40),
              const Center(child: CircularProgressIndicator()),
              const SizedBox(height: 16),
              const Text('Передаю ключи по защищённому каналу…', textAlign: TextAlign.center),
            ],
            if (phase == 'done') ...[
              const Icon(Icons.check_circle, size: 64, color: Color(0xFF4ADE80)),
              const SizedBox(height: 16),
              const Text('Устройство добавлено', textAlign: TextAlign.center, style: TextStyle(fontSize: 20)),
              const SizedBox(height: 8),
              const Text('История переписки синхронизируется, пока оба устройства в сети.',
                  textAlign: TextAlign.center, style: TextStyle(color: brandMuted)),
              const SizedBox(height: 20),
              FilledButton(onPressed: () => Navigator.pop(context), child: const Text('Готово')),
            ],
            if (error.isNotEmpty) ...[
              const SizedBox(height: 16),
              Text(error, style: const TextStyle(color: Colors.redAccent)),
            ],
          ]),
        ),
      ),
    );
  }
}
