// Подсказка «Отпустите, чтобы отправить» лежит поверх экрана чата, вне его Scaffold. Её текст — обычным
// шрифтом, без жёлтого подчёркивания и огромных букв (запасной стиль Flutter для текста без Material).

import 'package:flutter/material.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:netlyro/ui/drop_hint.dart';

void main() {
  for (final to in [null, 'Аня']) {
    testWidgets('подсказка перетаскивания без подчёркиваний и огромного шрифта (${to ?? 'Избранное'})',
        (tester) async {
      await tester.pumpWidget(MaterialApp(
        home: Stack(fit: StackFit.expand, children: [const ColoredBox(color: Colors.black), DropHint(to: to)]),
      ));
      expect(find.text('Отпустите, чтобы отправить'), findsOneWidget);
      expect(find.text(to == null ? 'файлы попадут в Избранное' : 'файлы для $to'), findsOneWidget);

      // Текст подсказки (значок со стрелкой — тоже RichText, но со своим шрифтом значков).
      final labels = find.descendant(of: find.byType(DropHint), matching: find.byType(Text));
      final texts = tester.widgetList<RichText>(find.descendant(of: labels, matching: find.byType(RichText)));
      expect(texts, hasLength(2));
      for (final t in texts) {
        final style = t.text.style!;
        expect(style.decoration == null || style.decoration == TextDecoration.none, isTrue,
            reason: '«${t.text.toPlainText()}» подчёркнут: ${style.decoration}');
        expect(style.fontSize, lessThanOrEqualTo(24), reason: '«${t.text.toPlainText()}»: шрифт ${style.fontSize}');
      }
    });
  }
}
