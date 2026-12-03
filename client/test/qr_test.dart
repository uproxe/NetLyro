// QR-код, который рисует приложение (личная ссылка, код нового устройства), распознаётся его же сканером
// (zxing-cpp) — так же, как со снимка экрана на компьютере.

import 'dart:typed_data';
import 'dart:ui' as ui;

import 'package:flutter/material.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:flutter_zxing/scanner.dart';
import 'package:qr_flutter/qr_flutter.dart';

Future<Uint8List> qrPng(String data) async {
  final painter = QrPainter(
    data: data,
    version: QrVersions.auto,
    gapless: true,
    emptyColor: Colors.white, // без фона PNG прозрачный, а прозрачное для распознавания — чёрное
  );
  final bytes = await painter.toImageData(480, format: ui.ImageByteFormat.png);
  return bytes!.buffer.asUint8List();
}

void main() {
  const links = [
    'netlyro://join?s=152.228.98.50%3A10443&fp=2SmEt9FGMB1ASJkcxuFhXCgsdTBM_ox1vzb5nFPdrbg&i=4b6f0d2c9a8e7f1d3c5b',
    'netlyro://contact?u=anna&s=chat.example.org&k=Zm9vYmFyYmF6cXV4cXV1eGNvcmdlZ3JhdWx0Z2FycGx5',
    // код нового устройства — 52 знака
    'ABCD-EFGH-IJKL-MNOP-QRST-UVWX-YZ23-4567-ABCD-EFGH-IJKL-MNOP-QRST',
  ];
  for (final link in links) {
    testWidgets('распознаётся: ${link.substring(0, 20)}…', (tester) async {
      final png = (await tester.runAsync(() => qrPng(link)))!;
      final code = await tester.runAsync(() => const BarcodeReader().read(png));
      expect(code?.text, link);
    });
  }

  testWidgets('на картинке без QR-кода — ничего', (tester) async {
    final recorder = ui.PictureRecorder();
    Canvas(recorder).drawRect(const Rect.fromLTWH(0, 0, 100, 100), Paint()..color = Colors.white);
    final png = (await tester.runAsync(() async {
      final img = await recorder.endRecording().toImage(100, 100);
      return (await img.toByteData(format: ui.ImageByteFormat.png))!.buffer.asUint8List();
    }))!;
    final code = await tester.runAsync(() => const BarcodeReader().read(png));
    expect(code, isNull);
  });
}
