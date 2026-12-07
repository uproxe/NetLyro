// Аватарки: свои и собеседников. Картинки хранит ядро (в зашифрованной базе на устройстве) — сервер их
// не видит. Здесь — кеш в памяти по отпечатку и подготовка своей фотографии: квадрат 256×256, JPEG до 40 КБ.

import 'dart:async';
import 'dart:convert';
import 'dart:typed_data';

import 'package:flutter/foundation.dart';
import 'package:image/image.dart' as img;

import 'bridge.dart';

class Avatars extends ChangeNotifier {
  Avatars._();
  static final I = Avatars._();

  /// Логин → (отпечаток, картинка).
  final _cache = <String, (String, Uint8List?)>{};
  final _loading = <String>{};
  StreamSubscription? _sub;

  /// Следить за сменой аватарок (вызвать один раз после запуска движка).
  void attach() {
    _sub ??= Engine.I.on('avatar').listen((v) {
      _cache.remove('${v['login']}');
      notifyListeners();
    });
  }

  /// Картинка с отпечатком `id`: из кеша, иначе загрузить (тогда придёт уведомление). Пустой `id` — нет;
  /// `?` — отпечаток неизвестен (экран звонка): какая есть.
  Uint8List? image(String login, String id) {
    if (id.isEmpty || login.isEmpty) return null;
    final c = _cache[login];
    if (c != null && (c.$1 == id || id == '?')) return c.$2;
    if (_loading.add(login)) {
      Engine.I.reqMap('avatars.get', {'login': login}).then((r) {
        final data = '${r['data'] ?? ''}';
        _cache[login] = ('${r['id'] ?? ''}', data.isEmpty ? null : base64Decode(data));
        notifyListeners();
      }).catchError((_) {}).whenComplete(() => _loading.remove(login));
    }
    return c?.$2;
  }
}

/// Самое большое, что примет ядро.
const maxAvatarBytes = 40000;

/// Фотография → квадрат по центру 256×256, JPEG; качество снижается, пока не уложится в предел.
/// Не картинка — `null`. Считается в отдельном изоляте, интерфейс не замирает.
Future<Uint8List?> prepareAvatar(Uint8List bytes) => compute(_prepare, bytes);

Uint8List? _prepare(Uint8List bytes) {
  final src = img.decodeImage(bytes);
  if (src == null) return null;
  final square = img.copyResizeCropSquare(img.bakeOrientation(src), size: 256, interpolation: img.Interpolation.average);
  for (final (size, q) in [(256, 85), (256, 70), (256, 55), (192, 60), (160, 50)]) {
    final pic = size == 256 ? square : img.copyResize(square, width: size, height: size);
    final out = img.encodeJpg(pic, quality: q);
    if (out.length <= maxAvatarBytes) return out;
  }
  return null;
}
