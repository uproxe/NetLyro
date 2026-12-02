// Кадры моста: то же устройство кадра, что в core/ffi/src/lib.rs.

import 'dart:typed_data';

import 'package:flutter_test/flutter_test.dart';
import 'package:netlyro/core/bridge.dart';

void main() {
  test('кадр JSON', () {
    final f = jsonFrame({'t': 'req', 'id': 7, 'op': 'state', 'body': {'текст': 'привет'}});
    expect(f[0], 0);
    final (v, data) = parseFrame(f);
    expect(v['id'], 7);
    expect(v['body']['текст'], 'привет');
    expect(data, isEmpty);
  });

  test('двоичный кадр', () {
    final payload = Uint8List.fromList(List.generate(1000, (i) => i % 251));
    final f = binaryFrame({'t': 'rtc.event', 'ev': 'binary', 'conn': 'c1', 'label': 'file-x'}, payload);
    expect(f[0], 1);
    final (v, data) = parseFrame(f);
    expect(v['label'], 'file-x');
    expect(data, payload);
  });

  test('понятные ошибки', () {
    expect(humanError(EngineError('network', 'x')), contains('Нет связи'));
    expect(humanError(EngineError('что-то', 'своё сообщение')), 'своё сообщение');
  });
}
