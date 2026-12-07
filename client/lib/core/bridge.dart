// Мост к движку на Rust (библиотека netlyro_ffi) через dart:ffi.
//
// Кадры в обе стороны: первый байт 0 — JSON; 1 — двоичный: u32 (little-endian) длина
// заголовка, заголовок JSON, затем данные. Подробности — в core/ffi/src/lib.rs.

import 'dart:async';
import 'dart:convert';
import 'dart:ffi';
import 'dart:io';
import 'dart:typed_data';

import 'package:ffi/ffi.dart';

typedef _CallbackNative = Void Function(Pointer<Uint8>, Size);
typedef _StartNative = Pointer<Uint8> Function(
    Pointer<Uint8>, Size, Pointer<NativeFunction<_CallbackNative>>, Pointer<Size>);
typedef _StartDart = Pointer<Uint8> Function(
    Pointer<Uint8>, int, Pointer<NativeFunction<_CallbackNative>>, Pointer<Size>);
typedef _PostNative = Int32 Function(Pointer<Uint8>, Size);
typedef _PostDart = int Function(Pointer<Uint8>, int);
typedef _FreeNative = Void Function(Pointer<Uint8>, Size);
typedef _FreeDart = void Function(Pointer<Uint8>, int);
typedef _StopNative = Void Function();
typedef _StopDart = void Function();
typedef _KeystoreNative = Int32 Function(Pointer<Uint8>, Size);
typedef _KeystoreDart = int Function(Pointer<Uint8>, int);

/// Ошибка движка: код (для решений интерфейса) и понятный текст.
class EngineError implements Exception {
  EngineError(this.code, this.message);

  factory EngineError.from(dynamic v) {
    if (v is Map) {
      return EngineError('${v['code'] ?? 'error'}', '${v['message'] ?? v}');
    }
    return EngineError('error', '$v');
  }

  final String code;
  final String message;

  @override
  String toString() => humanError(this);
}

/// Понятный текст ошибки для пользователя.
String humanError(Object e) {
  if (e is! EngineError) return '$e';
  switch (e.code) {
    case 'network':
      return 'Нет связи с сервером. Проверьте интернет и адрес сервера.';
    case 'bad_credentials':
      return 'Неверный логин или пароль.';
    case 'rate_limited':
      return 'Слишком много попыток. Подождите 15 минут.';
    case 'blocked':
      return 'Аккаунт заблокирован администратором.';
    case 'login_taken':
      return 'Этот логин уже занят.';
    case 'invite_required':
      return 'Регистрация только по приглашению — попросите у администратора ссылку.';
    case 'invite_invalid':
      return 'Приглашение недействительно или уже использовано.';
    case 'clock':
      return 'Часы устройства идут неверно — проверьте дату и время.';
    case 'unknown_device':
      return 'Это устройство отозвано. Войдите заново через «Добавить устройство».';
    case 'recover_required':
      return 'Аккаунт сброшен администратором — нужно восстановление.';
    case 'password_change_required':
      return 'Нужно сменить временный пароль.';
    case 'limit':
      return 'Достигнут предел сервера.';
    case 'not_found':
      return 'Не найдено.';
    case 'offline':
      return 'Нет нужного устройства в сети.';
    case 'key_changed':
      return 'Ключ собеседника сменился. Сверьте защитный код, прежде чем писать.';
    case 'code_mismatch':
      return 'Код не совпал. Начните добавление устройства заново.';
    case 'db_key':
      return 'Не удалось открыть зашифрованную базу.';
    default:
      return e.message;
  }
}

String _libraryPath() {
  // Для испытаний: путь к собранной библиотеке задаётся явно.
  const defined = String.fromEnvironment('NETLYRO_FFI');
  if (defined.isNotEmpty) return defined;
  final override = Platform.environment['NETLYRO_FFI'];
  if (override != null && override.isNotEmpty) return override;
  final exeDir = File(Platform.resolvedExecutable).parent.path;
  if (Platform.isAndroid) return 'libnetlyro_ffi.so';
  if (Platform.isWindows) return '$exeDir\\netlyro_ffi.dll';
  if (Platform.isMacOS) return '${File(exeDir).parent.path}/Frameworks/libnetlyro_ffi.dylib';
  return '$exeDir/lib/libnetlyro_ffi.so';
}

Uint8List jsonFrame(Map<String, dynamic> v) {
  final b = utf8.encode(jsonEncode(v));
  final f = Uint8List(b.length + 1);
  f[0] = 0;
  f.setRange(1, f.length, b);
  return f;
}

Uint8List binaryFrame(Map<String, dynamic> header, Uint8List data) {
  final h = utf8.encode(jsonEncode(header));
  final f = Uint8List(5 + h.length + data.length);
  f[0] = 1;
  ByteData.sublistView(f).setUint32(1, h.length, Endian.little);
  f.setRange(5, 5 + h.length, h);
  f.setRange(5 + h.length, f.length, data);
  return f;
}

/// Разбор кадра: заголовок и данные (для JSON-кадра — пустые).
(Map<String, dynamic>, Uint8List) parseFrame(Uint8List f) {
  if (f.isEmpty) throw const FormatException('пустой кадр');
  if (f[0] == 0) {
    return (jsonDecode(utf8.decode(Uint8List.sublistView(f, 1))) as Map<String, dynamic>, Uint8List(0));
  }
  final n = ByteData.sublistView(f).getUint32(1, Endian.little);
  final header = jsonDecode(utf8.decode(Uint8List.sublistView(f, 5, 5 + n))) as Map<String, dynamic>;
  return (header, Uint8List.sublistView(f, 5 + n));
}

/// Обработчик команд WebRTC от движка (реализован в rtc.dart).
abstract class RtcCommands {
  void handle(Map<String, dynamic> cmd, Uint8List data);
}

/// Движок: запросы, ответы, события.
class Engine {
  Engine._();
  static final Engine I = Engine._();

  // На iOS движок вкомпилирован в само приложение (статическая библиотека): своих .dylib в приложении для iOS
  // не бывает.
  late final DynamicLibrary _lib = Platform.isIOS ? DynamicLibrary.process() : DynamicLibrary.open(_libraryPath());
  late final _StartDart _start = _lib.lookupFunction<_StartNative, _StartDart>('nl_start');
  late final _PostDart _post = _lib.lookupFunction<_PostNative, _PostDart>('nl_post');
  late final _FreeDart _free = _lib.lookupFunction<_FreeNative, _FreeDart>('nl_free');
  late final _StopDart _stop = _lib.lookupFunction<_StopNative, _StopDart>('nl_stop');
  late final _KeystoreDart _keystore =
      _lib.lookupFunction<_KeystoreNative, _KeystoreDart>('nl_keystore_available');

  NativeCallable<_CallbackNative>? _callback;
  final _events = StreamController<Map<String, dynamic>>.broadcast();
  final Map<int, Completer<dynamic>> _pending = {};
  int _next = 0;
  bool running = false;
  RtcCommands? rtc;

  /// События движка (`e` — тип события).
  Stream<Map<String, dynamic>> get events => _events.stream;

  /// Поток событий одного типа.
  Stream<Map<String, dynamic>> on(String e) => events.where((v) => v['e'] == e);

  /// Есть ли хранилище ключей ОС (иначе база защищается паролем).
  bool keystoreAvailable(String dataDir) {
    final b = utf8.encode(dataDir);
    final p = malloc<Uint8>(b.length);
    try {
      p.asTypedList(b.length).setAll(0, b);
      return _keystore(p, b.length) == 1;
    } finally {
      malloc.free(p);
    }
  }

  /// Запустить движок. Ошибка — [EngineError] (например, `need_passphrase`).
  Map<String, dynamic> start(Map<String, dynamic> config) {
    _callback ??= NativeCallable<_CallbackNative>.listener(_onFrame);
    final b = utf8.encode(jsonEncode(config));
    final p = malloc<Uint8>(b.length);
    final outLen = malloc<Size>();
    try {
      p.asTypedList(b.length).setAll(0, b);
      final r = _start(p, b.length, _callback!.nativeFunction, outLen);
      final n = outLen.value;
      final bytes = Uint8List.fromList(r.asTypedList(n));
      _free(r, n);
      final (v, _) = parseFrame(bytes);
      if (v['error'] != null) throw EngineError.from(v['error']);
      running = true;
      return (v['ok'] as Map?)?.cast<String, dynamic>() ?? {};
    } finally {
      malloc.free(p);
      malloc.free(outLen);
    }
  }

  void stop() {
    if (running) _stop();
    running = false;
  }

  void _onFrame(Pointer<Uint8> ptr, int len) {
    final bytes = Uint8List.fromList(ptr.asTypedList(len));
    _free(ptr, len);
    final Map<String, dynamic> v;
    final Uint8List data;
    try {
      (v, data) = parseFrame(bytes);
    } catch (_) {
      return;
    }
    switch (v['t']) {
      case 'reply':
        final c = _pending.remove(v['id']);
        if (c == null) return;
        if (v.containsKey('error')) {
          c.completeError(EngineError.from(v['error']));
        } else {
          c.complete(v['ok']);
        }
      case 'event':
        _events.add(v);
      case 'rtc':
        rtc?.handle(v, data);
    }
  }

  void _send(Uint8List f) {
    final p = malloc<Uint8>(f.length);
    try {
      p.asTypedList(f.length).setAll(0, f);
      _post(p, f.length);
    } finally {
      malloc.free(p);
    }
  }

  void postJson(Map<String, dynamic> v) => _send(jsonFrame(v));

  void postBinary(Map<String, dynamic> header, Uint8List data) => _send(binaryFrame(header, data));

  /// Запрос к движку. Ответ — JSON (Map, List или значение); ошибка — [EngineError].
  Future<dynamic> req(String op, [Map<String, dynamic> body = const {}]) {
    final id = ++_next;
    final c = Completer<dynamic>();
    _pending[id] = c;
    postJson({'t': 'req', 'id': id, 'op': op, 'body': body});
    return c.future;
  }

  Future<Map<String, dynamic>> reqMap(String op, [Map<String, dynamic> body = const {}]) async {
    final v = await req(op, body);
    return v is Map ? v.cast<String, dynamic>() : <String, dynamic>{};
  }

  Future<List<Map<String, dynamic>>> reqList(String op, [Map<String, dynamic> body = const {}]) async {
    final v = await req(op, body);
    if (v is! List) return [];
    return v.whereType<Map>().map((e) => e.cast<String, dynamic>()).toList();
  }
}
