#!/usr/bin/env python3
"""Доводка платформенных папок, созданных `flutter create`, под NetLyro.

Платформенные папки не хранятся в репозитории: CI создаёт их свежей версией Flutter и вносит
сюда только то, что отличает NetLyro (название, разрешения, ключ базы на Android, песочница macOS).

    python tool/prepare.py android|linux|windows|macos|ios
"""

import pathlib
import re
import shutil
import sys

ROOT = pathlib.Path(__file__).resolve().parent.parent
PLAT = ROOT / "platform"
NAME = "NetLyro"


def patch(path: pathlib.Path, pairs, required=True):
    s = path.read_text(encoding="utf-8")
    for old, new in pairs:
        if old not in s:
            if required:
                sys.exit(f"{path}: не найдено «{old[:60]}» — шаблон Flutter изменился")
            continue
        s = s.replace(old, new)
    path.write_text(s, encoding="utf-8")


def android():
    app = ROOT / "android" / "app"
    kt = app / "src" / "main" / "kotlin" / "io" / "github" / "uproxe" / "netlyro"
    for old in (app / "src" / "main" / "kotlin").rglob("MainActivity.*"):
        old.unlink()
    for old in (app / "src" / "main").rglob("java/**/MainActivity.java"):
        old.unlink()
    kt.mkdir(parents=True, exist_ok=True)
    shutil.copy(PLAT / "android" / "MainActivity.kt", kt / "MainActivity.kt")
    xml = app / "src" / "main" / "res" / "xml"
    xml.mkdir(parents=True, exist_ok=True)
    shutil.copy(PLAT / "android" / "file_paths.xml", xml / "file_paths.xml")
    drawable = app / "src" / "main" / "res" / "drawable"
    drawable.mkdir(parents=True, exist_ok=True)
    shutil.copy(PLAT / "android" / "ic_stat_netlyro.xml", drawable / "ic_stat_netlyro.xml")

    manifest = app / "src" / "main" / "AndroidManifest.xml"
    patch(manifest, [
        ('<manifest xmlns:android="http://schemas.android.com/apk/res/android">',
         '<manifest xmlns:android="http://schemas.android.com/apk/res/android"\n'
         '    xmlns:tools="http://schemas.android.com/tools">\n'
         '    <uses-permission android:name="android.permission.INTERNET"/>\n'
         '    <uses-permission android:name="android.permission.ACCESS_NETWORK_STATE"/>\n'
         '    <uses-permission android:name="android.permission.ACCESS_WIFI_STATE"/>\n'
         '    <uses-permission android:name="android.permission.CHANGE_NETWORK_STATE"/>\n'
         # Звонки: микрофон, громкая связь, экран у уха, вибрация.
         '    <uses-permission android:name="android.permission.RECORD_AUDIO"/>\n'
         '    <uses-permission android:name="android.permission.MODIFY_AUDIO_SETTINGS"/>\n'
         '    <uses-permission android:name="android.permission.WAKE_LOCK"/>\n'
         '    <uses-permission android:name="android.permission.VIBRATE"/>\n'
         # Фоновая служба «на связи» и её тип во время звонка.
         '    <uses-permission android:name="android.permission.FOREGROUND_SERVICE"/>\n'
         '    <uses-permission android:name="android.permission.FOREGROUND_SERVICE_SPECIAL_USE"/>\n'
         '    <uses-permission android:name="android.permission.FOREGROUND_SERVICE_MICROPHONE"/>\n'
         '    <uses-permission android:name="android.permission.FOREGROUND_SERVICE_PHONE_CALL"/>\n'
         '    <uses-permission android:name="android.permission.MANAGE_OWN_CALLS"/>\n'
         '    <uses-permission android:name="android.permission.RECEIVE_BOOT_COMPLETED"/>\n'
         '    <uses-permission android:name="android.permission.REQUEST_IGNORE_BATTERY_OPTIMIZATIONS"/>\n'
         # Уведомления и входящий звонок на весь экран.
         '    <uses-permission android:name="android.permission.POST_NOTIFICATIONS"/>\n'
         '    <uses-permission android:name="android.permission.USE_FULL_SCREEN_INTENT"/>\n'
         # Сканирование QR-кодов камерой. Камера не обязательна: без неё приложение ставится, код вводится.
         '    <uses-permission android:name="android.permission.CAMERA"/>\n'
         '    <uses-feature android:name="android.hardware.camera" android:required="false"/>\n'
         # Плагин камеры добавляет запись на карту памяти (для видео) — приложению она не нужна.
         '    <uses-permission android:name="android.permission.WRITE_EXTERNAL_STORAGE" tools:node="remove"/>'),
        ('android:label="netlyro"', f'android:label="{NAME}"'),
        ('        <meta-data\n            android:name="flutterEmbedding"',
         '        <provider\n'
         '            android:name="androidx.core.content.FileProvider"\n'
         '            android:authorities="${applicationId}.files"\n'
         '            android:exported="false"\n'
         '            android:grantUriPermissions="true">\n'
         '            <meta-data\n'
         '                android:name="android.support.FILE_PROVIDER_PATHS"\n'
         '                android:resource="@xml/file_paths" />\n'
         '        </provider>\n'
         '        <service\n'
         '            android:name=".NetLyroService"\n'
         '            android:exported="false"\n'
         '            android:foregroundServiceType="specialUse|microphone|phoneCall">\n'
         '            <property\n'
         '                android:name="android.app.PROPERTY_SPECIAL_USE_FGS_SUBTYPE"\n'
         '                android:value="Постоянное соединение с собственным сервером пользователя: входящие '
         'сообщения и звонки без сервисов Google" />\n'
         '        </service>\n'
         '        <receiver android:name=".CallActionReceiver" android:exported="false" />\n'
         '        <receiver android:name=".BootReceiver" android:exported="true">\n'
         '            <intent-filter>\n'
         '                <action android:name="android.intent.action.BOOT_COMPLETED" />\n'
         '                <action android:name="android.intent.action.MY_PACKAGE_REPLACED" />\n'
         '            </intent-filter>\n'
         '        </receiver>\n'
         '        <meta-data\n            android:name="flutterEmbedding"'),
    ])

    gradle = app / "build.gradle.kts"
    s = gradle.read_text(encoding="utf-8")
    s, n = re.subn(r"minSdk = [^\n]+", "minSdk = 26", s)
    if n != 1:
        sys.exit("build.gradle.kts: не найден minSdk")
    s += '\ndependencies {\n    implementation("androidx.core:core:1.16.0")\n}\n'
    # Проверка lint при сборке выпуска падает внутри самого lint на плагинах камеры (camera_android_camerax,
    # image_picker_android) — это ошибка инструмента, а не кода; для сборки APK она не нужна.
    s += '\nandroid {\n    lint {\n        checkReleaseBuilds = false\n    }\n}\n'
    gradle.write_text(s, encoding="utf-8")


def linux():
    runner = ROOT / "linux" / "runner"
    # Значок в трее, «крестик — свернуть в трей», уведомления, одна копия программы (platform/linux).
    shutil.copy(PLAT / "linux" / "netlyro_desktop.h", runner / "netlyro_desktop.h")
    patch(runner / "my_application.cc", [
        ('"netlyro"', f'"{NAME}"'),
        ('#include "flutter/generated_plugin_registrant.h"',
         '#include "flutter/generated_plugin_registrant.h"\n#include "netlyro_desktop.h"'),
        # Автозапуск при входе в систему — сразу в трей, без окна (если значок будет).
        ("  gtk_widget_show(gtk_widget_get_toplevel(GTK_WIDGET(view)));",
         "  if (!netlyro_desktop::KeepHidden()) {\n"
         "    gtk_widget_show(gtk_widget_get_toplevel(GTK_WIDGET(view)));\n  }"),
        # Повторный запуск, пока программа работает, показывает её окно, а не открывает второе.
        ("  MyApplication* self = MY_APPLICATION(application);\n\n  GtkWindow* window =",
         "  MyApplication* self = MY_APPLICATION(application);\n"
         "  if (netlyro_desktop::Present()) {\n    return;\n  }\n\n  GtkWindow* window ="),
        ("  fl_register_plugins(FL_PLUGIN_REGISTRY(view));",
         "  fl_register_plugins(FL_PLUGIN_REGISTRY(view));\n  netlyro_desktop::Attach(window, view);"),
        ("  g_application_activate(application);\n  *exit_status = 0;",
         "  if (!netlyro_desktop::SkipActivate(application)) {\n    g_application_activate(application);\n  }\n"
         "  *exit_status = 0;"),
        ("G_APPLICATION_NON_UNIQUE", "netlyro_desktop::AppFlags()"),
    ])


def windows():
    runner = ROOT / "windows" / "runner"
    # Значок в трее, «крестик — свернуть в трей», уведомления, одна копия программы (platform/windows).
    shutil.copy(PLAT / "windows" / "netlyro_desktop.h", runner / "netlyro_desktop.h")
    patch(runner / "main.cpp", [
        ('L"netlyro"', f'L"{NAME}"'),
        ('#include "flutter_window.h"', '#include "flutter_window.h"\n#include "netlyro_desktop.h"'),
        # NetLyro уже запущен (например, свёрнут в трей) — показать его окно и выйти. В код C++ вставляется
        # только ASCII: компилятор читает файлы без BOM в кодировке системы.
        ("  // Attach to console when present",
         "  if (netlyro_desktop::AnotherInstance()) {\n    return EXIT_SUCCESS;\n  }\n\n"
         "  // Attach to console when present"),
    ])
    window = runner / "flutter_window.cpp"
    if window.read_text(encoding="utf-8").count("this->Show();") != 1:
        sys.exit(f"{window}: ожидался один вызов this->Show() — шаблон Flutter изменился")
    patch(window, [
        ('#include "flutter/generated_plugin_registrant.h"',
         '#include "flutter/generated_plugin_registrant.h"\n#include "netlyro_desktop.h"'),
        ("RegisterPlugins(flutter_controller_->engine());",
         "RegisterPlugins(flutter_controller_->engine());\n"
         "  netlyro_desktop::Attach(GetHandle(), flutter_controller_->view()->GetNativeWindow(),\n"
         "                          flutter_controller_->engine()->messenger());"),
        # Автозапуск вместе с Windows — сразу в трей, без окна.
        ("this->Show();", "if (!netlyro_desktop::StartHidden()) {\n      this->Show();\n    }"),
        # Крестик, значок в трее, просьба второй копии — раньше Flutter.
        ("  // Give Flutter, including plugins, an opportunity to handle window messages.",
         "  if (auto handled = netlyro_desktop::Handle(hwnd, message, wparam, lparam)) {\n"
         "    return *handled;\n  }\n\n"
         "  // Give Flutter, including plugins, an opportunity to handle window messages."),
    ])
    patch(runner / "Runner.rc", [
        ('VALUE "FileDescription", "netlyro"', f'VALUE "FileDescription", "{NAME}"'),
        ('VALUE "ProductName", "netlyro"', f'VALUE "ProductName", "{NAME}"'),
    ])


def macos():
    runner = ROOT / "macos" / "Runner"
    # Значок в строке меню, «закрыть окно — остаться на связи», уведомления, открытие при входе в систему.
    for f in ("Release.entitlements", "DebugProfile.entitlements", "AppDelegate.swift", "MainFlutterWindow.swift"):
        shutil.copy(PLAT / "macos" / f, runner / f)
    patch(runner / "Configs" / "AppInfo.xcconfig", [("PRODUCT_NAME = netlyro", f"PRODUCT_NAME = {NAME}")])
    # Без описания macOS закрывает приложение при первом обращении к микрофону.
    patch(runner / "Info.plist", [
        ('<plist version="1.0">\n<dict>\n',
         '<plist version="1.0">\n<dict>\n'
         "\t<key>NSMicrophoneUsageDescription</key>\n"
         "\t<string>Микрофон нужен для звонков. Звук идёт напрямую собеседнику и нигде не записывается.</string>\n"),
    ])


def ios():
    """iOS: приложение без подписи — её делает AltStore или Sideloadly своим Apple ID при установке.
    Движок (Rust) вкомпилирован статически: libnetlyro_ffi.a кладётся в ios/Runner перед сборкой."""
    runner = ROOT / "ios" / "Runner"
    plist = runner / "Info.plist"
    s = plist.read_text(encoding="utf-8")
    s = re.sub(r"(<key>CFBundleDisplayName</key>\s*<string>)[^<]*(</string>)", rf"\g<1>{NAME}\g<2>", s)
    s = re.sub(r"(<key>CFBundleName</key>\s*<string>)[^<]*(</string>)", rf"\g<1>{NAME}\g<2>", s)
    plist.write_text(s, encoding="utf-8")
    patch(plist, [
        ('<plist version="1.0">\n<dict>\n',
         '<plist version="1.0">\n<dict>\n'
         "\t<key>NSMicrophoneUsageDescription</key>\n"
         "\t<string>Микрофон нужен для звонков. Звук идёт напрямую собеседнику и нигде не записывается.</string>\n"
         "\t<key>NSCameraUsageDescription</key>\n"
         "\t<string>Камера нужна, чтобы сканировать QR-коды приглашений, контактов и новых устройств.</string>\n"
         "\t<key>NSPhotoLibraryUsageDescription</key>\n"
         "\t<string>Фото нужны, чтобы распознать QR-код со снимка или отправить фото собеседнику.</string>\n"
         "\t<key>NSLocalNetworkUsageDescription</key>\n"
         "\t<string>Локальная сеть — для прямого соединения с собеседником, если вы в одной сети.</string>\n"
         # разговор продолжается, если свернуть приложение
         "\t<key>UIBackgroundModes</key>\n\t<array>\n\t\t<string>audio</string>\n\t</array>\n"
         # принятые файлы видны в «Файлах»: «На iPhone» → NetLyro
         "\t<key>UIFileSharingEnabled</key>\n\t<true/>\n"
         "\t<key>LSSupportsOpeningDocumentsInPlace</key>\n\t<true/>\n"),
    ])
    pbx = ROOT / "ios" / "Runner.xcodeproj" / "project.pbxproj"
    s = pbx.read_text(encoding="utf-8")
    marker = "PRODUCT_BUNDLE_IDENTIFIER = io.github.uproxe.netlyro;"
    if s.count(marker) < 3:
        sys.exit(f"{pbx}: ожидалось 3 конфигурации приложения, найдено {s.count(marker)} — шаблон Flutter изменился")
    # Движок — статическая библиотека, его функции ищутся через dlsym(DynamicLibrary.process): компоновщик не должен
    # их выбросить (-force_load, -export_dynamic), а strip — убрать из таблицы символов (non-global).
    s = s.replace(marker, marker + (
        '\n\t\t\t\tOTHER_LDFLAGS = ("$(inherited)", "-force_load", "$(PROJECT_DIR)/Runner/libnetlyro_ffi.a", '
        '"-Wl,-export_dynamic", "-framework", "Security", "-framework", "CoreFoundation", '
        '"-framework", "SystemConfiguration", "-lc++", );'
        '\n\t\t\t\tSTRIP_STYLE = "non-global";'
        '\n\t\t\t\tDEAD_CODE_STRIPPING = NO;'))
    s = re.sub(r"IPHONEOS_DEPLOYMENT_TARGET = \d+\.\d+;", "IPHONEOS_DEPLOYMENT_TARGET = 15.0;", s)
    pbx.write_text(s, encoding="utf-8")
    # Работа в фоне, уведомления, звук звонка — свой класс в AppDelegate.swift (так он точно в составе Runner
    # и не нужно править список файлов проекта), регистрируется рядом с модулями Flutter.
    delegate = runner / "AppDelegate.swift"
    s = delegate.read_text(encoding="utf-8")
    reg = re.search(r"GeneratedPluginRegistrant\.register\(with: ([^)]+)\)", s)
    if not reg:
        sys.exit(f"{delegate}: не найдена регистрация модулей — шаблон Flutter изменился")
    if "NetLyroPlatform" not in s:
        s = s.replace(reg.group(0), reg.group(0) + (
            f'\n    if let r = {reg.group(1)}.registrar(forPlugin: "NetLyroPlatform") {{'
            f"\n      NetLyroPlatform.register(with: r)\n    }}"), 1)
        s = ("import AVFoundation\nimport UserNotifications\n" + s.rstrip() + "\n\n"
             + (PLAT / "ios" / "NetLyroPlatform.swift").read_text(encoding="utf-8"))
        delegate.write_text(s, encoding="utf-8")
    podfile = ROOT / "ios" / "Podfile"
    if podfile.exists():
        p = podfile.read_text(encoding="utf-8")
        p = re.sub(r"^#?\s*platform :ios, '[\d.]+'", "platform :ios, '15.0'", p, flags=re.M)
        podfile.write_text(p, encoding="utf-8")


if __name__ == "__main__":
    # Консоль Windows по умолчанию не в UTF-8 — русский текст иначе не выводится.
    sys.stdout.reconfigure(encoding="utf-8")
    sys.stderr.reconfigure(encoding="utf-8")
    {"android": android, "linux": linux, "windows": windows, "macos": macos, "ios": ios}[sys.argv[1]]()
    print(f"платформа {sys.argv[1]}: готово")
