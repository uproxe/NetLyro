// Linux без пакета (архив tar.gz, например на Steam Deck): ярлык в меню приложений и значок.
// Панель задач KDE и GNOME под Wayland находит значок окна по ярлыку с именем, равным id приложения
// (io.github.uproxe.netlyro.desktop). Без ярлыка вместо значка — заглушка (у KDE — жёлтый круг с «W»).
// Пакет .deb ставит ярлык сам — тогда здесь ничего не делаем.

import 'dart:io';

const appId = 'io.github.uproxe.netlyro';

/// Создать или обновить ярлык в ~/.local/share/applications (если программу перенесли — путь обновится).
Future<void> ensureLinuxDesktopEntry() async {
  if (!Platform.isLinux) return;
  try {
    final exe = Platform.resolvedExecutable;
    if (exe.startsWith('/opt/') || exe.startsWith('/usr/')) return; // поставлено пакетом
    if (Platform.environment['FLATPAK_ID'] != null) return; // Flatpak ставит ярлык сам
    final home = Platform.environment['HOME'] ?? '';
    if (home.isEmpty) return;
    final data = (Platform.environment['XDG_DATA_HOME'] ?? '').isNotEmpty
        ? Platform.environment['XDG_DATA_HOME']!
        : '$home/.local/share';
    final dir = File(exe).parent.path;

    // значок лежит рядом с программой (netlyro.png в архиве)
    final icon = File('$data/icons/hicolor/512x512/apps/$appId.png');
    final src = File('$dir/netlyro.png');
    if (await src.exists() && (!await icon.exists() || await icon.length() != await src.length())) {
      await icon.parent.create(recursive: true);
      await src.copy(icon.path);
    }

    final desktop = File('$data/applications/$appId.desktop');
    if (await desktop.exists()) {
      final old = await desktop.readAsString();
      if (!old.contains('X-NetLyro-Portable=true')) return; // ярлык поставил кто-то другой — не трогаем
    }
    final content = '''[Desktop Entry]
Type=Application
Name=NetLyro
GenericName=Мессенджер
Comment=Приватный мессенджер со звонками
Exec=${desktopExecQuote(exe)}
Icon=${await icon.exists() ? icon.path : appId}
Terminal=false
Categories=Network;InstantMessaging;Chat;
Keywords=мессенджер;чат;звонки;messenger;chat;
StartupWMClass=netlyro
X-NetLyro-Portable=true
''';
    if (await desktop.exists() && await desktop.readAsString() == content) return;
    await desktop.parent.create(recursive: true);
    await desktop.writeAsString(content);
    // меню и панели узнают о новом ярлыке сами; базу ярлыков обновляем, если есть чем
    try {
      await Process.run('update-desktop-database', [desktop.parent.path]);
    } catch (_) {}
  } catch (_) {
    // ярлык — удобство, не повод мешать запуску
  }
}

/// Путь в строке Exec по правилам freedesktop: в кавычках, с экранированием.
String desktopExecQuote(String path) {
  final esc = path.replaceAllMapped(RegExp(r'([\\"`$])'), (m) => '\\${m[1]}');
  return '"$esc"';
}
