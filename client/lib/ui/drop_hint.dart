// «Отпустите, чтобы отправить»: поверх чата, пока над окном держат перетаскиваемые файлы (компьютер).

import 'package:flutter/material.dart';

import 'common.dart';

/// Подсказка на всё окно чата. Щелчков не перехватывает. Своя прозрачная подложка Material: подсказка лежит
/// поверх экрана, вне его Scaffold, и без неё текст получал запасной стиль Flutter — огромный шрифт с жёлтым
/// подчёркиванием.
class DropHint extends StatelessWidget {
  const DropHint({super.key, required this.to});

  /// Кому (имя собеседника); null — в Избранное.
  final String? to;

  @override
  Widget build(BuildContext context) {
    return IgnorePointer(
      child: Material(
        type: MaterialType.transparency,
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
                child: Padding(
                  padding: const EdgeInsets.symmetric(horizontal: 16),
                  child: Column(mainAxisSize: MainAxisSize.min, children: [
                    const Icon(Icons.file_upload_outlined, size: 56, color: brandAccent),
                    const SizedBox(height: 14),
                    const Text('Отпустите, чтобы отправить',
                        textAlign: TextAlign.center,
                        style: TextStyle(fontSize: 20, fontWeight: FontWeight.w600, color: Colors.white)),
                    const SizedBox(height: 6),
                    Text(to == null ? 'файлы попадут в Избранное' : 'файлы для $to',
                        textAlign: TextAlign.center, style: const TextStyle(fontSize: 15, color: brandMuted)),
                  ]),
                ),
              ),
            ),
          ),
        ),
      ),
    );
  }
}
