// Сканирование QR-кодов: приглашение, личная ссылка собеседника, код нового устройства.
// Телефон — камерой; компьютер — из картинки (снимок экрана или фото), камера у компьютеров есть не всегда.
// Распознавание — zxing-cpp (flutter_zxing), без сервисов Google.

import 'dart:io';

import 'package:file_picker/file_picker.dart';
import 'package:flutter/material.dart';
import 'package:flutter_zxing/scanner.dart';

import 'common.dart';

/// Есть ли камера для сканирования на этой системе.
bool get canScanWithCamera => Platform.isAndroid || Platform.isIOS;

/// Сканирует QR-код и возвращает его текст (`null` — закрыли или кода нет).
Future<String?> scanQr(BuildContext context, {required String hint}) async {
  if (canScanWithCamera) {
    final b = await scanBarcode(context, formats: {BarcodeFormat.qrCode}, hint: hint);
    return b?.text.trim();
  }
  return readQrFromImage();
}

/// QR-код с картинки: выбрать файл и распознать.
Future<String?> readQrFromImage() async {
  final files = await FilePicker.pickFiles(dialogTitle: 'Картинка с QR-кодом', type: FileType.image);
  if (files.isEmpty) return null;
  final p = files.first.path;
  if (p == null) {
    toast('Не удалось прочитать картинку.');
    return null;
  }
  final b = await const BarcodeReader().read(await File(p).readAsBytes());
  if (b == null || b.text.trim().isEmpty) {
    toast('На картинке не найден QR-код.');
    return null;
  }
  return b.text.trim();
}

/// Кнопка «сканировать» для поля ввода: камера на телефоне, картинка на компьютере.
class ScanQrButton extends StatelessWidget {
  const ScanQrButton({super.key, required this.hint, required this.onText});

  final String hint;
  final ValueChanged<String> onText;

  @override
  Widget build(BuildContext context) => IconButton(
        tooltip: canScanWithCamera ? 'Сканировать QR-код' : 'QR-код с картинки',
        icon: Icon(canScanWithCamera ? Icons.qr_code_scanner : Icons.image_search),
        onPressed: () async {
          final t = await guard(() => scanQr(context, hint: hint));
          if (t != null && t.isNotEmpty) onText(t);
        },
      );
}

/// Две кнопки в конце поля: сканировать и вставить из буфера.
class ScanOrPaste extends StatelessWidget {
  const ScanOrPaste({super.key, required this.hint, required this.onText, required this.onPaste});

  final String hint;
  final ValueChanged<String> onText;
  final VoidCallback onPaste;

  @override
  Widget build(BuildContext context) => Row(mainAxisSize: MainAxisSize.min, children: [
        ScanQrButton(hint: hint, onText: onText),
        IconButton(tooltip: 'Вставить', icon: const Icon(Icons.content_paste), onPressed: onPaste),
      ]);
}
