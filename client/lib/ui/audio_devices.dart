// Выбор микрофона и вывода звука — в настройках и прямо во время разговора.

import 'dart:io';

import 'package:flutter/material.dart';

import '../core/audio.dart';
import 'common.dart';

/// Окно выбора устройств звука. [live] — идёт разговор: выбор применяется сразу.
Future<void> showAudioDevices(BuildContext context, {bool live = false}) async {
  final inputs = await audioInputs();
  final outputs = await audioOutputs();
  if (!context.mounted) return;
  await showModalBottomSheet<void>(
    context: context,
    isScrollControlled: true,
    showDragHandle: true,
    builder: (ctx) => StatefulBuilder(builder: (ctx, setSheet) {
      Widget group(String title, IconData icon, List<AudioDevice> list, String current, Future<void> Function(String) pick) {
        return Column(crossAxisAlignment: CrossAxisAlignment.stretch, children: [
          ListTile(leading: Icon(icon), title: Text(title, style: const TextStyle(fontWeight: FontWeight.w600))),
          RadioGroup<String>(
            groupValue: current,
            onChanged: (v) async {
              await pick(v ?? '');
              setSheet(() {});
            },
            child: Column(children: [
              const RadioListTile<String>(value: '', title: Text('Как в системе')),
              for (final d in list) RadioListTile<String>(value: d.id, title: Text(d.label)),
              if (list.isEmpty)
                const ListTile(
                  dense: true,
                  title: Text('Система не сообщила список — используется устройство по умолчанию.',
                      style: TextStyle(color: brandMuted)),
                ),
            ]),
          ),
        ]);
      }

      return SafeArea(
        child: ConstrainedBox(
          constraints: BoxConstraints(maxHeight: MediaQuery.of(ctx).size.height * 0.8),
          child: ListView(shrinkWrap: true, children: [
            group('Микрофон', Icons.mic_none, inputs, AudioPrefs.input, (id) async {
              AudioPrefs.input = id;
              await AudioPrefs.save();
              if (live) await applyAudioInput();
            }),
            group(Platform.isAndroid ? 'Звук разговора' : 'Динамики или наушники', Icons.headphones, outputs,
                AudioPrefs.output, (id) async {
              AudioPrefs.output = id;
              await AudioPrefs.save();
              if (live) await applyAudioOutput();
            }),
            const Padding(
              padding: EdgeInsets.fromLTRB(16, 4, 16, 16),
              child: Text(
                'Эхоподавление, шумоподавление и автоусиление включены всегда. Выбор свой у каждого устройства.',
                style: TextStyle(color: brandMuted, fontSize: 12),
              ),
            ),
          ]),
        ),
      );
    }),
  );
}
