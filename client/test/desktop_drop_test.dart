// Файлы, перетащенные в окно на компьютере: события канала netlyro/desktop (как их шлют Windows, macOS и Linux)
// доходят до открытого чата.

import 'dart:io';

import 'package:flutter/services.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:netlyro/core/desktop.dart';

Future<void> _native(String method, [Object? args]) async {
  final data = const StandardMethodCodec().encodeMethodCall(MethodCall(method, args));
  await TestDefaultBinaryMessengerBinding.instance.defaultBinaryMessenger
      .handlePlatformMessage('netlyro/desktop', data, (_) {});
}

void main() {
  TestWidgetsFlutterBinding.ensureInitialized();

  test('перетаскивание: подсказка и файлы — верхнему чату, без чата — подсказка «откройте чат»', () async {
    if (!Desktop.supported) return;
    final dir = await Directory.systemTemp.createTemp('netlyro-drop');
    addTearDown(() => dir.delete(recursive: true));
    await Desktop.load(dir.path);

    await _native('dragEnter');
    expect(Desktop.dragging.value, isTrue);
    await _native('dragLeave');
    expect(Desktop.dragging.value, isFalse);

    var nowhere = 0;
    Desktop.onDropNowhere = () => nowhere++;
    await _native('dragEnter');
    await _native('drop', {'paths': ['/tmp/a.txt']});
    expect(Desktop.dragging.value, isFalse, reason: 'после броска подсказка прячется');
    expect(nowhere, 1, reason: 'чата на экране нет');

    final lower = <List<String>>[];
    final upper = <List<String>>[];
    var upperVisible = true;
    bool lowerTarget(List<String> p) {
      lower.add(p);
      return true;
    }

    bool upperTarget(List<String> p) {
      if (!upperVisible) return false;
      upper.add(p);
      return true;
    }

    Desktop.addDropTarget(lowerTarget);
    Desktop.addDropTarget(upperTarget);
    await _native('drop', {'paths': ['/tmp/a.txt', r'C:\Users\u\b.pdf', '']});
    expect(upper, [
      ['/tmp/a.txt', r'C:\Users\u\b.pdf'],
    ]);
    expect(lower, isEmpty);

    // Верхний чат не на виду (поверх него другой экран) — файлы ему не достаются.
    upperVisible = false;
    await _native('drop', {'paths': ['/tmp/c.txt']});
    expect(lower, [
      ['/tmp/c.txt'],
    ]);

    Desktop.removeDropTarget(upperTarget);
    Desktop.removeDropTarget(lowerTarget);
    await _native('drop', {'paths': ['/tmp/d.txt']});
    expect(nowhere, 2);

    // Пустой бросок (не файлы) — ничего.
    await _native('drop', {'paths': <String>[]});
    expect(nowhere, 2);
  });
}
