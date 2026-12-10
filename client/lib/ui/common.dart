// Общие элементы интерфейса: тема, аватар, форматирование, диалоги.

import 'dart:async';

import 'package:file_picker/file_picker.dart';
import 'package:flutter/material.dart';
import 'package:flutter/services.dart';

import '../core/avatars.dart';
import '../core/bridge.dart';

const brandBg = Color(0xFF0B1220);
const brandSurface = Color(0xFF111A2E);
const brandCard = Color(0xFF16213A);
const brandAccent = Color(0xFF38BDF8);
const brandMuted = Color(0xFF8A9BB8);

ThemeData buildTheme() {
  final scheme = ColorScheme.fromSeed(
    seedColor: brandAccent,
    brightness: Brightness.dark,
  ).copyWith(
    primary: brandAccent,
    onPrimary: const Color(0xFF04121D),
    surface: brandSurface,
    surfaceContainerHighest: brandCard,
    secondary: const Color(0xFF7DD3FC),
  );
  return ThemeData(
    useMaterial3: true,
    colorScheme: scheme,
    scaffoldBackgroundColor: brandBg,
    appBarTheme: const AppBarTheme(backgroundColor: brandBg, surfaceTintColor: Colors.transparent, centerTitle: false),
    navigationBarTheme: const NavigationBarThemeData(backgroundColor: brandSurface),
    navigationRailTheme: const NavigationRailThemeData(backgroundColor: brandSurface),
    inputDecorationTheme: InputDecorationTheme(
      filled: true,
      fillColor: brandCard,
      border: OutlineInputBorder(borderRadius: BorderRadius.circular(12), borderSide: BorderSide.none),
    ),
    snackBarTheme: const SnackBarThemeData(behavior: SnackBarBehavior.floating),
    dividerTheme: const DividerThemeData(color: Color(0xFF1E2A44)),
  );
}

/// Открытый сейчас чат (логин собеседника) — чтобы не сообщать о сообщениях, которые и так видны.
String? openChat;

/// Ключ навигатора — для диалогов из глобальных обработчиков событий.
final navKey = GlobalKey<NavigatorState>();
final messengerKey = GlobalKey<ScaffoldMessengerState>();

void toast(String text) {
  messengerKey.currentState?.showSnackBar(SnackBar(content: Text(text)));
}

void showError(Object e) => toast(humanError(e));

/// Выполнить запрос с показом ошибки; `null` — не удалось.
Future<T?> guard<T>(Future<T> Function() f) async {
  try {
    return await f();
  } catch (e) {
    showError(e);
    return null;
  }
}

/// Окно выбора файлов системы. Если оно не открылось — подсказка, а не тишина (раньше на macOS скрепка
/// молча ничего не делала).
Future<List<PlatformFile>> pickFilesOrToast({required String title, FileType type = FileType.any}) async {
  try {
    return await FilePicker.pickFiles(dialogTitle: title, type: type);
  } catch (e) {
    toast('Не открылось окно выбора файла: ${e is PlatformException ? (e.message ?? e.code) : e}');
    return const [];
  }
}

/// Окно выбора папки (путь на компьютере); не открылось — подсказка.
Future<String?> pickFolderOrToast({required String title}) async {
  try {
    final u = await FilePicker.pickDirectory(dialogTitle: title);
    return u == null || u.scheme != 'file' ? null : u.toFilePath();
  } catch (e) {
    toast('Не открылось окно выбора папки: ${e is PlatformException ? (e.message ?? e.code) : e}');
    return null;
  }
}

Future<void> copyText(String text, [String what = 'Скопировано']) async {
  await Clipboard.setData(ClipboardData(text: text));
  toast(what);
}

Future<bool> confirm(BuildContext context, String title, String text, {String ok = 'Да', bool danger = false}) async {
  final r = await showDialog<bool>(
    context: context,
    builder: (c) => AlertDialog(
      title: Text(title),
      content: Text(text),
      actions: [
        TextButton(onPressed: () => Navigator.pop(c, false), child: const Text('Отмена')),
        FilledButton(
          style: danger ? FilledButton.styleFrom(backgroundColor: Colors.redAccent) : null,
          onPressed: () => Navigator.pop(c, true),
          child: Text(ok),
        ),
      ],
    ),
  );
  return r == true;
}

Future<String?> askText(
  BuildContext context,
  String title, {
  String hint = '',
  String initial = '',
  bool obscure = false,
  String ok = 'Готово',
}) async {
  final c = TextEditingController(text: initial);
  final r = await showDialog<String>(
    context: context,
    builder: (ctx) => AlertDialog(
      title: Text(title),
      content: TextField(
        controller: c,
        autofocus: true,
        obscureText: obscure,
        decoration: InputDecoration(hintText: hint),
        onSubmitted: (v) => Navigator.pop(ctx, v),
      ),
      actions: [
        TextButton(onPressed: () => Navigator.pop(ctx), child: const Text('Отмена')),
        FilledButton(onPressed: () => Navigator.pop(ctx, c.text), child: Text(ok)),
      ],
    ),
  );
  return r;
}

/// Чат «Избранное» — заметки для себя (идентификатор в ядре; логин собеседника с `@` не начинается).
const savedChat = '@saved';

/// Фон списка чатов и переписки: тёмно-синий переход и бесшовный узор из мелких значков на тему общения
/// (assets/pattern.png — плитка 360×360 при плотности ×3, перерисовывается client/tool/pattern.py).
/// У Scaffold внутри — прозрачный фон.
class PatternBackground extends StatelessWidget {
  const PatternBackground({super.key, required this.child});
  final Widget child;

  static const decoration = BoxDecoration(
    gradient: LinearGradient(
      begin: Alignment.topLeft,
      end: Alignment(0.35, 1),
      colors: [Color(0xFF10224A), Color(0xFF0C1834), Color(0xFF0A1226)],
      stops: [0, 0.55, 1],
    ),
    image: DecorationImage(image: AssetImage('assets/pattern.png'), repeat: ImageRepeat.repeat, scale: 3),
  );

  @override
  Widget build(BuildContext context) => DecoratedBox(decoration: decoration, child: child);
}

/// Значок «Избранного» вместо буквы собеседника.
class SavedAvatar extends StatelessWidget {
  const SavedAvatar({super.key, this.size = 44});
  final double size;

  @override
  Widget build(BuildContext context) => CircleAvatar(
        radius: size / 2,
        backgroundColor: brandAccent.withValues(alpha: 0.22),
        child: Icon(Icons.bookmark, color: brandAccent, size: size * 0.5),
      );
}

Color _avatarColor(String s) {
  const colors = [
    Color(0xFF38BDF8),
    Color(0xFF818CF8),
    Color(0xFF34D399),
    Color(0xFFF472B6),
    Color(0xFFFBBF24),
    Color(0xFFA78BFA),
    Color(0xFF2DD4BF),
    Color(0xFFFB923C),
  ];
  var h = 0;
  for (final c in s.codeUnits) {
    h = (h * 31 + c) & 0x7fffffff;
  }
  return colors[h % colors.length];
}

/// Кружок собеседника: его фотография (если он её поставил) или первая буква имени.
class Avatar extends StatelessWidget {
  const Avatar(this.name, {super.key, this.online = false, this.size = 44, this.login = '', this.avatarId = ''});
  final String name;
  final bool online;
  final double size;
  /// Чья аватарка и её отпечаток (из `contacts.list`, `chats.list`, `state`); пустой — буква.
  final String login;
  final String avatarId;

  @override
  Widget build(BuildContext context) {
    final letter = name.isEmpty ? '?' : name.characters.first.toUpperCase();
    return SizedBox(
      width: size,
      height: size,
      child: Stack(
        children: [
          ListenableBuilder(
            listenable: Avatars.I,
            builder: (context, _) {
              final pic = Avatars.I.image(login, avatarId);
              return CircleAvatar(
                radius: size / 2,
                backgroundColor: _avatarColor(name).withValues(alpha: 0.25),
                backgroundImage: pic == null ? null : MemoryImage(pic),
                child: pic != null
                    ? null
                    : Text(letter,
                        style: TextStyle(color: _avatarColor(name), fontWeight: FontWeight.w600, fontSize: size * 0.4)),
              );
            },
          ),
          if (online)
            Positioned(
              right: 0,
              bottom: 0,
              child: Container(
                width: size * 0.28,
                height: size * 0.28,
                decoration: BoxDecoration(
                  color: const Color(0xFF22C55E),
                  shape: BoxShape.circle,
                  border: Border.all(color: brandBg, width: 2),
                ),
              ),
            ),
        ],
      ),
    );
  }
}

String two(int n) => n.toString().padLeft(2, '0');

/// Время сообщения: сегодня — часы, иначе — дата.
String formatTime(int ms) {
  if (ms <= 0) return '';
  final t = DateTime.fromMillisecondsSinceEpoch(ms);
  final now = DateTime.now();
  if (t.year == now.year && t.month == now.month && t.day == now.day) return '${two(t.hour)}:${two(t.minute)}';
  const months = ['янв', 'фев', 'мар', 'апр', 'мая', 'июн', 'июл', 'авг', 'сен', 'окт', 'ноя', 'дек'];
  final y = t.year == now.year ? '' : ' ${t.year}';
  return '${t.day} ${months[t.month - 1]}$y';
}

String formatClock(int ms) {
  final t = DateTime.fromMillisecondsSinceEpoch(ms);
  return '${two(t.hour)}:${two(t.minute)}';
}

String formatDay(int ms) {
  final t = DateTime.fromMillisecondsSinceEpoch(ms);
  final now = DateTime.now();
  final today = DateTime(now.year, now.month, now.day);
  final day = DateTime(t.year, t.month, t.day);
  final diff = today.difference(day).inDays;
  if (diff == 0) return 'Сегодня';
  if (diff == 1) return 'Вчера';
  const months = [
    'января', 'февраля', 'марта', 'апреля', 'мая', 'июня',
    'июля', 'августа', 'сентября', 'октября', 'ноября', 'декабря',
  ];
  return '${t.day} ${months[t.month - 1]}${t.year == now.year ? '' : ' ${t.year}'}';
}

String formatSize(num bytes) {
  if (bytes < 1024) return '$bytes Б';
  if (bytes < 1024 * 1024) return '${(bytes / 1024).toStringAsFixed(0)} КБ';
  if (bytes < 1024 * 1024 * 1024) return '${(bytes / 1024 / 1024).toStringAsFixed(1)} МБ';
  return '${(bytes / 1024 / 1024 / 1024).toStringAsFixed(2)} ГБ';
}

String plural(int n, String one, String few, String many) {
  final m10 = n % 10, m100 = n % 100;
  if (m10 == 1 && m100 != 11) return one;
  if (m10 >= 2 && m10 <= 4 && (m100 < 12 || m100 > 14)) return few;
  return many;
}

/// Значок статуса исходящего сообщения.
Widget statusIcon(String status, {double size = 15}) {
  switch (status) {
    case 'queued':
      return Icon(Icons.schedule, size: size, color: brandMuted);
    case 'sent':
      return Icon(Icons.done, size: size, color: brandMuted);
    case 'delivered':
      return Icon(Icons.done_all, size: size, color: brandMuted);
    case 'read':
      return Icon(Icons.done_all, size: size, color: brandAccent);
    default:
      return Icon(Icons.error_outline, size: size, color: Colors.redAccent);
  }
}

String statusText(String status) => switch (status) {
      'queued' => 'ждёт, пока собеседник появится в сети',
      'sent' => 'отправлено',
      'delivered' => 'доставлено',
      'read' => 'прочитано',
      _ => 'не доставлено',
    };

/// Подписка на события движка с отложенным обновлением (чтобы не дёргать список на каждое событие).
class Debounced {
  Debounced(this.f, [this.delay = const Duration(milliseconds: 150)]);
  final void Function() f;
  final Duration delay;
  Timer? _t;
  void call() {
    _t?.cancel();
    _t = Timer(delay, f);
  }

  void cancel() => _t?.cancel();
}

/// Подписки на события, которые отменяются вместе с экраном.
mixin EngineEvents<T extends StatefulWidget> on State<T> {
  final List<StreamSubscription> _subs = [];

  void listen(String e, void Function(Map<String, dynamic> v) f) {
    _subs.add(Engine.I.on(e).listen((v) {
      if (mounted) f(v);
    }));
  }

  @override
  void dispose() {
    for (final s in _subs) {
      s.cancel();
    }
    super.dispose();
  }
}

class SectionTitle extends StatelessWidget {
  const SectionTitle(this.text, {super.key});
  final String text;

  @override
  Widget build(BuildContext context) => Padding(
        padding: const EdgeInsets.fromLTRB(16, 20, 16, 8),
        child: Text(text.toUpperCase(),
            style: const TextStyle(color: brandMuted, fontSize: 12, letterSpacing: 0.8, fontWeight: FontWeight.w600)),
      );
}

/// Логотип (значок приложения).
class Logo extends StatelessWidget {
  const Logo({super.key, this.size = 72});
  final double size;

  @override
  Widget build(BuildContext context) => ClipRRect(
        borderRadius: BorderRadius.circular(size * 0.22),
        child: Image.asset('assets/icon_small.png', width: size, height: size, filterQuality: FilterQuality.medium),
      );
}
