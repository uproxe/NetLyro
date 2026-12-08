// Экран звонка: поверх всего приложения, пока идёт звонок (и ещё пару секунд с итогом).

import 'dart:async';
import 'dart:io';

import 'package:flutter/material.dart';

import '../core/bridge.dart';
import '../core/calls.dart';
import 'audio_devices.dart';
import 'common.dart';

class CallOverlay extends StatelessWidget {
  const CallOverlay({super.key});

  @override
  Widget build(BuildContext context) {
    return ListenableBuilder(
      listenable: Calls.I,
      builder: (context, _) {
        final c = Calls.I.call ?? Calls.I.last;
        if (c == null) return const SizedBox.shrink();
        return Positioned.fill(child: _CallView(c: c, ended: Calls.I.call == null));
      },
    );
  }
}

class _CallView extends StatefulWidget {
  const _CallView({required this.c, required this.ended});
  final Map<String, dynamic> c;
  final bool ended;

  @override
  State<_CallView> createState() => _CallViewState();
}

class _CallViewState extends State<_CallView> {
  Timer? tick;
  bool busy = false;

  @override
  void initState() {
    super.initState();
    tick = Timer.periodic(const Duration(seconds: 1), (_) {
      if (mounted) setState(() {});
    });
  }

  @override
  void dispose() {
    tick?.cancel();
    super.dispose();
  }

  Future<void> _do(Future<void> Function() f) async {
    if (busy) return;
    setState(() => busy = true);
    try {
      await f();
    } catch (e) {
      toast(e is EngineError ? humanError(e) : '$e'.replaceFirst('Bad state: ', ''));
    } finally {
      if (mounted) setState(() => busy = false);
    }
  }

  String _status(Map<String, dynamic> c) {
    if (widget.ended) {
      final secs = (c['seconds'] as num?)?.toInt() ?? 0;
      final r = '${c['result']}';
      if (r == 'answered') return 'Звонок завершён · ${callDuration(secs)}';
      return callResultText(r, c['outgoing'] == true);
    }
    final relay = c['relay'] == true ? ' · через сервер' : '';
    switch ('${c['state']}') {
      case 'calling':
        return 'Вызов…';
      case 'ringing':
        return 'Звонит…';
      case 'incoming':
        return 'Входящий звонок';
      case 'connecting':
        return 'Соединение…';
      case 'active':
        if (c['reconnecting'] == true) return 'Связь прервалась — восстанавливаю…';
        final since = (c['since'] as num?)?.toInt();
        final secs = since == null ? 0 : (DateTime.now().millisecondsSinceEpoch - since) ~/ 1000;
        return '${callDuration(secs < 0 ? 0 : secs)}$relay';
    }
    return '';
  }

  @override
  Widget build(BuildContext context) {
    final c = widget.c;
    final name = Calls.I.nameOf(c);
    final st = '${c['state']}';
    final incoming = !widget.ended && st == 'incoming';
    final muted = c['muted'] == true;
    final phone = Platform.isAndroid || Platform.isIOS;
    return Material(
      color: const Color(0xF00B1220),
      child: SafeArea(
        child: Center(
          child: ConstrainedBox(
            constraints: const BoxConstraints(maxWidth: 420),
            child: Padding(
              padding: const EdgeInsets.all(24),
              child: Column(children: [
                const Spacer(flex: 2),
                Avatar(name, size: 96, login: '${c['peer'] ?? ''}', avatarId: '?'),
                const SizedBox(height: 20),
                Text(name,
                    style: Theme.of(context).textTheme.headlineSmall, textAlign: TextAlign.center, maxLines: 2),
                const SizedBox(height: 8),
                Text(_status(c), style: const TextStyle(color: brandMuted, fontSize: 15), textAlign: TextAlign.center),
                if (!widget.ended && st != 'incoming')
                  const Padding(
                    padding: EdgeInsets.only(top: 6),
                    child: Text('Сквозное шифрование', style: TextStyle(color: brandMuted, fontSize: 12)),
                  ),
                const Spacer(flex: 3),
                if (widget.ended)
                  const SizedBox(height: 72)
                else if (incoming)
                  Row(mainAxisAlignment: MainAxisAlignment.spaceEvenly, children: [
                    _RoundButton(
                      icon: Icons.call_end,
                      label: 'Отклонить',
                      color: const Color(0xFFDC2626),
                      onTap: busy ? null : () => _do(() => Calls.I.reject()),
                    ),
                    _RoundButton(
                      icon: Icons.call,
                      label: 'Ответить',
                      color: const Color(0xFF16A34A),
                      onTap: busy ? null : () => _do(() => Calls.I.accept()),
                    ),
                  ])
                else
                  Row(mainAxisAlignment: MainAxisAlignment.spaceEvenly, children: [
                    _RoundButton(
                      icon: muted ? Icons.mic_off : Icons.mic,
                      label: muted ? 'Микрофон выкл.' : 'Микрофон',
                      color: muted ? Colors.white : const Color(0xFF334155),
                      fg: muted ? Colors.black : Colors.white,
                      onTap: () => _do(() => Calls.I.mute(!muted)),
                    ),
                    _RoundButton(
                      icon: Icons.call_end,
                      label: 'Завершить',
                      color: const Color(0xFFDC2626),
                      onTap: () => _do(() => Calls.I.hangup()),
                    ),
                    if (phone)
                      _RoundButton(
                        icon: Calls.I.speaker ? Icons.volume_up : Icons.volume_down,
                        label: 'Громкая связь',
                        color: Calls.I.speaker ? Colors.white : const Color(0xFF334155),
                        fg: Calls.I.speaker ? Colors.black : Colors.white,
                        onTap: () => _do(() => Calls.I.setSpeaker(!Calls.I.speaker)),
                      ),
                    _RoundButton(
                      icon: Icons.headset_mic_outlined,
                      label: 'Устройства',
                      color: const Color(0xFF334155),
                      onTap: () => showAudioDevices(context, live: true),
                    ),
                  ]),
                const SizedBox(height: 32),
              ]),
            ),
          ),
        ),
      ),
    );
  }
}

class _RoundButton extends StatelessWidget {
  const _RoundButton({required this.icon, required this.label, required this.color, this.fg, this.onTap});
  final IconData icon;
  final String label;
  final Color color;
  final Color? fg;
  final VoidCallback? onTap;

  @override
  Widget build(BuildContext context) {
    return Column(mainAxisSize: MainAxisSize.min, children: [
      Material(
        color: onTap == null ? color.withValues(alpha: 0.5) : color,
        shape: const CircleBorder(),
        child: InkWell(
          customBorder: const CircleBorder(),
          onTap: onTap,
          child: SizedBox(width: 68, height: 68, child: Icon(icon, size: 30, color: fg ?? Colors.white)),
        ),
      ),
      const SizedBox(height: 8),
      Text(label, style: const TextStyle(fontSize: 12, color: brandMuted)),
    ]);
  }
}
