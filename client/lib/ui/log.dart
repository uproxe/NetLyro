// «Журнал работы»: последние записи движка — соединения с сервером и устройствами, передачи файлов,
// синхронизация своих устройств, добавление устройства. Текстов сообщений в журнале нет. Нужен, чтобы
// понять, что пошло не так, и переслать разработчику (кнопка «Скопировать»).

import 'dart:io';

import 'package:flutter/material.dart';

import '../core/bridge.dart';
import 'common.dart';

class LogScreen extends StatefulWidget {
  const LogScreen({super.key});

  @override
  State<LogScreen> createState() => _LogScreenState();
}

class _LogScreenState extends State<LogScreen> {
  List<String> lines = [];
  String version = '';
  bool loading = true;

  @override
  void initState() {
    super.initState();
    _load();
  }

  static String _two(int v) => v.toString().padLeft(2, '0');

  static String _time(int ms) {
    final t = DateTime.fromMillisecondsSinceEpoch(ms);
    return '${_two(t.day)}.${_two(t.month)} ${_two(t.hour)}:${_two(t.minute)}:${_two(t.second)}';
  }

  Future<void> _load() async {
    try {
      final r = await Engine.I.reqMap('log.get');
      final list = (r['lines'] as List?) ?? const [];
      if (!mounted) return;
      setState(() {
        lines = [
          for (final x in list)
            if (x is Map) '${_time((x['t'] as num?)?.toInt() ?? 0)}  ${x['s'] ?? ''}',
        ];
        version = '${r['version'] ?? ''}';
        loading = false;
      });
    } catch (e) {
      if (!mounted) return;
      setState(() => loading = false);
      showError(e);
    }
  }

  String get _text => 'NetLyro $version (${Platform.operatingSystem})\n${lines.join('\n')}';

  @override
  Widget build(BuildContext context) {
    return Scaffold(
      appBar: AppBar(
        title: const Text('Журнал работы'),
        actions: [
          IconButton(tooltip: 'Обновить', icon: const Icon(Icons.refresh), onPressed: _load),
          IconButton(
            tooltip: 'Скопировать',
            icon: const Icon(Icons.copy),
            onPressed: lines.isEmpty ? null : () => copyText(_text, 'Журнал скопирован'),
          ),
        ],
      ),
      body: loading
          ? const Center(child: CircularProgressIndicator())
          : lines.isEmpty
              ? const Center(child: Text('Записей пока нет', style: TextStyle(color: brandMuted)))
              : SelectionArea(
                  child: ListView.builder(
                    // Новые записи внизу, список открывается на них.
                    reverse: true,
                    padding: const EdgeInsets.fromLTRB(12, 8, 12, 24),
                    itemCount: lines.length + 1,
                    itemBuilder: (context, i) {
                      if (i == lines.length) {
                        return const Padding(
                          padding: EdgeInsets.only(bottom: 12),
                          child: Text(
                            'Последние записи о работе приложения: соединения, передачи файлов, добавление '
                            'устройств. Текстов сообщений здесь нет. Если что-то не работает — скопируйте журнал '
                            'и перешлите его разработчику.',
                            style: TextStyle(color: brandMuted, fontSize: 12),
                          ),
                        );
                      }
                      return Padding(
                        padding: const EdgeInsets.symmetric(vertical: 1),
                        child: Text(
                          lines[lines.length - 1 - i],
                          style: const TextStyle(fontFamily: 'monospace', fontSize: 12, height: 1.3),
                        ),
                      );
                    },
                  ),
                ),
    );
  }
}
