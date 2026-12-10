// NetLyro на Linux: значок в трее (StatusNotifierItem через libayatana-appindicator3 или libappindicator3 —
// загружается, только если она есть в системе), «крестик — свернуть в трей», уведомления
// (org.freedesktop.Notifications по D-Bus), одна копия программы, запуск свёрнутым (--minimized, для
// автозапуска), файлы, перетащенные в окно. Подключается в runner/my_application.cc (tool/prepare.py); канал с приложением —
// netlyro/desktop (lib/core/desktop.dart).
//
// Без области значков (GNOME без расширения AppIndicator, игровой режим Steam Deck) или без библиотеки
// значка нет, и крестик закрывает программу, как раньше.
#pragma once

#include <dlfcn.h>
#include <flutter_linux/flutter_linux.h>
#include <gio/gio.h>
#include <gtk/gtk.h>

#include <cstring>
#include <map>
#include <string>

namespace netlyro_desktop {

// Функции libappindicator (заголовков в системе может не быть — объявляем сами).
using IndicatorNew = void* (*)(const gchar*, const gchar*, int);
using IndicatorSetStatus = void (*)(void*, int);
using IndicatorSetMenu = void (*)(void*, GtkMenu*);
using IndicatorSetTitle = void (*)(void*, const gchar*);

constexpr int kCategoryCommunications = 1;  // APP_INDICATOR_CATEGORY_COMMUNICATIONS
constexpr int kStatusActive = 1;            // APP_INDICATOR_STATUS_ACTIVE

struct State {
  GtkWindow* window = nullptr;
  FlMethodChannel* channel = nullptr;
  GDBusConnection* bus = nullptr;
  // Крестик прячет окно (настройка «Сворачивать в трей при закрытии»).
  bool close_to_tray = false;
  // Выход по-настоящему: «Выйти» в меню значка.
  bool quitting = false;
  void* indicator = nullptr;
  // Для приложения: ok — значок есть; no-host — в оболочке нет области значков; no-lib — нет библиотеки.
  std::string tray_status = "no-host";
  std::string icon;
  std::string label_open = "NetLyro";
  std::string label_quit = "Quit";
  // Номер уведомления → чат (открыть по щелчку).
  std::map<guint32, std::string> notes;
  // Над окном держат файлы (приложение показывает подсказку).
  bool dragging = false;
};

inline State& S() {
  static State state;
  return state;
}

inline GDBusConnection* Bus() {
  State& s = S();
  if (s.bus == nullptr) {
    s.bus = g_bus_get_sync(G_BUS_TYPE_SESSION, nullptr, nullptr);
  }
  return s.bus;
}

// Запуск свёрнутым в трей (автозапуск при входе в систему).
inline bool StartHidden() {
  gchar* data = nullptr;
  gsize length = 0;
  if (!g_file_get_contents("/proc/self/cmdline", &data, &length, nullptr)) {
    return false;
  }
  bool found = false;
  for (gsize i = 0; i < length; i += strlen(data + i) + 1) {
    if (strcmp(data + i, "--minimized") == 0) {
      found = true;
      break;
    }
  }
  g_free(data);
  return found;
}

inline void* IndicatorLib() {
  static void* lib = nullptr;
  static bool tried = false;
  if (!tried) {
    tried = true;
    lib = dlopen("libayatana-appindicator3.so.1", RTLD_NOW | RTLD_GLOBAL);
    if (lib == nullptr) {
      lib = dlopen("libappindicator3.so.1", RTLD_NOW | RTLD_GLOBAL);
    }
  }
  return lib;
}

// В оболочке есть область значков (KDE, XFCE, Cinnamon, GNOME с расширением AppIndicator).
inline bool HasTrayHost() {
  GDBusConnection* bus = Bus();
  if (bus == nullptr) {
    return false;
  }
  g_autoptr(GVariant) reply = g_dbus_connection_call_sync(
      bus, "org.freedesktop.DBus", "/org/freedesktop/DBus", "org.freedesktop.DBus", "NameHasOwner",
      g_variant_new("(s)", "org.kde.StatusNotifierWatcher"), G_VARIANT_TYPE("(b)"), G_DBUS_CALL_FLAGS_NONE,
      1000, nullptr, nullptr);
  gboolean has = FALSE;
  if (reply != nullptr) {
    g_variant_get(reply, "(b)", &has);
  }
  return has != FALSE;
}

// Запустились свёрнутыми и значок будет — окно не показываем.
inline bool KeepHidden() {
  return StartHidden() && IndicatorLib() != nullptr && HasTrayHost();
}

inline void ShowMain() {
  State& s = S();
  if (s.window == nullptr) {
    return;
  }
  gtk_widget_show(GTK_WIDGET(s.window));
  gtk_window_deiconify(s.window);
  gtk_window_present(s.window);
}

inline void Quit() {
  State& s = S();
  s.quitting = true;
  if (s.window != nullptr) {
    gtk_widget_destroy(GTK_WIDGET(s.window));
  }
}

inline void OnMenuOpen(GtkMenuItem* item, gpointer data) {
  ShowMain();
}

inline void OnMenuQuit(GtkMenuItem* item, gpointer data) {
  Quit();
}

inline void TrayCreate() {
  State& s = S();
  if (s.indicator != nullptr) {
    return;
  }
  void* lib = IndicatorLib();
  if (lib == nullptr) {
    s.tray_status = "no-lib";
    return;
  }
  if (!HasTrayHost()) {
    s.tray_status = "no-host";
    return;
  }
  auto make = reinterpret_cast<IndicatorNew>(dlsym(lib, "app_indicator_new"));
  auto set_status = reinterpret_cast<IndicatorSetStatus>(dlsym(lib, "app_indicator_set_status"));
  auto set_menu = reinterpret_cast<IndicatorSetMenu>(dlsym(lib, "app_indicator_set_menu"));
  auto set_title = reinterpret_cast<IndicatorSetTitle>(dlsym(lib, "app_indicator_set_title"));
  if (make == nullptr || set_status == nullptr || set_menu == nullptr) {
    s.tray_status = "no-lib";
    return;
  }
  GtkWidget* menu = gtk_menu_new();
  GtkWidget* open_item = gtk_menu_item_new_with_label(s.label_open.c_str());
  GtkWidget* quit_item = gtk_menu_item_new_with_label(s.label_quit.c_str());
  g_signal_connect(open_item, "activate", G_CALLBACK(OnMenuOpen), nullptr);
  g_signal_connect(quit_item, "activate", G_CALLBACK(OnMenuQuit), nullptr);
  gtk_menu_shell_append(GTK_MENU_SHELL(menu), open_item);
  gtk_menu_shell_append(GTK_MENU_SHELL(menu), gtk_separator_menu_item_new());
  gtk_menu_shell_append(GTK_MENU_SHELL(menu), quit_item);
  gtk_widget_show_all(menu);
  s.indicator = make(APPLICATION_ID, s.icon.empty() ? APPLICATION_ID : s.icon.c_str(), kCategoryCommunications);
  if (s.indicator == nullptr) {
    s.tray_status = "no-lib";
    return;
  }
  if (set_title != nullptr) {
    set_title(s.indicator, "NetLyro");
  }
  set_menu(s.indicator, GTK_MENU(menu));
  set_status(s.indicator, kStatusActive);
  s.tray_status = "ok";
}

inline gboolean OnDelete(GtkWidget* widget, GdkEvent* event, gpointer data) {
  State& s = S();
  if (s.close_to_tray && s.indicator != nullptr && !s.quitting) {
    gtk_widget_hide(widget);
    return TRUE;
  }
  return FALSE;
}

inline void OnDestroy(GtkWidget* widget, gpointer data) {
  S().window = nullptr;
}

inline void OnNotified(GObject* source, GAsyncResult* result, gpointer data) {
  gchar* chat = static_cast<gchar*>(data);
  g_autoptr(GVariant) reply = g_dbus_connection_call_finish(G_DBUS_CONNECTION(source), result, nullptr);
  if (reply != nullptr) {
    guint32 id = 0;
    g_variant_get(reply, "(u)", &id);
    State& s = S();
    if (s.notes.size() > 100) {
      s.notes.erase(s.notes.begin());
    }
    s.notes[id] = chat;
  }
  g_free(chat);
}

// Уведомление рабочего стола; щелчок по нему открывает чат.
inline void Notify(const std::string& title, const std::string& body, const std::string& chat) {
  State& s = S();
  if (Bus() == nullptr) {
    return;
  }
  g_autofree gchar* safe_body = g_markup_escape_text(body.c_str(), -1);
  GVariantBuilder* actions = g_variant_builder_new(G_VARIANT_TYPE("as"));
  g_variant_builder_add(actions, "s", "default");
  g_variant_builder_add(actions, "s", s.label_open.c_str());
  GVariantBuilder* hints = g_variant_builder_new(G_VARIANT_TYPE("a{sv}"));
  g_variant_builder_add(hints, "{sv}", "desktop-entry", g_variant_new_string(APPLICATION_ID));
  const gchar* icon = s.icon.empty() ? APPLICATION_ID : s.icon.c_str();
  GVariant* params = g_variant_new("(susssasa{sv}i)", "NetLyro", 0u, icon, title.c_str(), safe_body, actions,
                                   hints, -1);
  g_variant_builder_unref(actions);
  g_variant_builder_unref(hints);
  g_dbus_connection_call(s.bus, "org.freedesktop.Notifications", "/org/freedesktop/Notifications",
                         "org.freedesktop.Notifications", "Notify", params, G_VARIANT_TYPE("(u)"),
                         G_DBUS_CALL_FLAGS_NONE, -1, nullptr, OnNotified, g_strdup(chat.c_str()));
}

inline void OnAction(GDBusConnection* connection, const gchar* sender, const gchar* path, const gchar* iface,
                     const gchar* signal, GVariant* parameters, gpointer data) {
  guint32 id = 0;
  const gchar* key = nullptr;
  g_variant_get(parameters, "(u&s)", &id, &key);
  State& s = S();
  auto it = s.notes.find(id);
  if (it == s.notes.end()) {
    return;
  }
  const std::string chat = it->second;
  s.notes.erase(it);
  ShowMain();
  if (s.channel != nullptr) {
    g_autoptr(FlValue) args = fl_value_new_map();
    fl_value_set_string_take(args, "chat", fl_value_new_string(chat.c_str()));
    fl_method_channel_invoke_method(s.channel, "open", args, nullptr, nullptr, nullptr);
  }
}

inline std::string Text(FlValue* args, const char* key) {
  if (args == nullptr || fl_value_get_type(args) != FL_VALUE_TYPE_MAP) {
    return std::string();
  }
  FlValue* v = fl_value_lookup_string(args, key);
  if (v == nullptr || fl_value_get_type(v) != FL_VALUE_TYPE_STRING) {
    return std::string();
  }
  return fl_value_get_string(v);
}

inline bool Flag(FlValue* args, const char* key) {
  if (args == nullptr || fl_value_get_type(args) != FL_VALUE_TYPE_MAP) {
    return false;
  }
  FlValue* v = fl_value_lookup_string(args, key);
  return v != nullptr && fl_value_get_type(v) == FL_VALUE_TYPE_BOOL && fl_value_get_bool(v);
}

inline void OnCall(FlMethodChannel* channel, FlMethodCall* call, gpointer data) {
  State& s = S();
  const gchar* method = fl_method_call_get_name(call);
  FlValue* args = fl_method_call_get_args(call);
  g_autoptr(FlMethodResponse) response = nullptr;
  if (strcmp(method, "setup") == 0) {
    s.close_to_tray = Flag(args, "close_to_tray");
    const std::string open_text = Text(args, "open");
    const std::string quit_text = Text(args, "quit");
    const std::string icon = Text(args, "icon");
    if (!open_text.empty()) {
      s.label_open = open_text;
    }
    if (!quit_text.empty()) {
      s.label_quit = quit_text;
    }
    if (!icon.empty()) {
      s.icon = icon;
    }
    TrayCreate();
    g_autoptr(FlValue) status = fl_value_new_string(s.tray_status.c_str());
    response = FL_METHOD_RESPONSE(fl_method_success_response_new(status));
  } else if (strcmp(method, "notify") == 0) {
    Notify(Text(args, "title"), Text(args, "body"), Text(args, "chat"));
    response = FL_METHOD_RESPONSE(fl_method_success_response_new(nullptr));
  } else if (strcmp(method, "show") == 0) {
    ShowMain();
    response = FL_METHOD_RESPONSE(fl_method_success_response_new(nullptr));
  } else if (strcmp(method, "active") == 0) {
    const bool active = s.window != nullptr && gtk_widget_get_visible(GTK_WIDGET(s.window)) &&
                        gtk_window_is_active(s.window);
    g_autoptr(FlValue) value = fl_value_new_bool(active);
    response = FL_METHOD_RESPONSE(fl_method_success_response_new(value));
  } else {
    response = FL_METHOD_RESPONSE(fl_method_not_implemented_response_new());
  }
  fl_method_call_respond(call, response, nullptr);
}

// ----- файлы, перетащенные в окно -----

inline void Emit(const char* method, FlValue* args) {
  State& s = S();
  if (s.channel != nullptr) {
    fl_method_channel_invoke_method(s.channel, method, args, nullptr, nullptr, nullptr);
  }
}

// Над окном файлы (другие данные сюда не доходят: GTK отвечает «нельзя» сам).
inline gboolean OnDragMotion(GtkWidget* widget, GdkDragContext* context, gint x, gint y, guint time,
                             gpointer data) {
  State& s = S();
  if (!s.dragging) {
    s.dragging = true;
    Emit("dragEnter", nullptr);
  }
  return TRUE;
}

// Увели мимо окна (GTK зовёт это и перед тем, как файлы бросили).
inline void OnDragLeave(GtkWidget* widget, GdkDragContext* context, guint time, gpointer data) {
  State& s = S();
  if (s.dragging) {
    s.dragging = false;
    Emit("dragLeave", nullptr);
  }
}

// Файлы бросили: список путей. В Flatpak это пути портала документов (/run/user/…/doc/…) — по ним файлы
// доступны программе из песочницы.
inline void OnDragData(GtkWidget* widget, GdkDragContext* context, gint x, gint y, GtkSelectionData* selection,
                       guint info, guint time, gpointer data) {
  S().dragging = false;
  FlValue* paths = fl_value_new_list();
  gchar** uris = gtk_selection_data_get_uris(selection);
  if (uris != nullptr) {
    for (gchar** u = uris; *u != nullptr; ++u) {
      gchar* path = g_filename_from_uri(*u, nullptr, nullptr);
      if (path == nullptr) {
        continue;
      }
      gchar* text = g_filename_to_utf8(path, -1, nullptr, nullptr, nullptr);
      if (text != nullptr) {
        fl_value_append_take(paths, fl_value_new_string(text));
        g_free(text);
      }
      g_free(path);
    }
    g_strfreev(uris);
  }
  g_autoptr(FlValue) args = fl_value_new_map();
  fl_value_set_string_take(args, "paths", paths);
  Emit("drop", args);
}

inline void DropTarget(GtkWidget* widget) {
  GtkTargetList* targets = gtk_target_list_new(nullptr, 0);
  // Flatpak: сначала — передача через портал (файлы из домашней папки иначе не видны песочнице).
  if (g_file_test("/.flatpak-info", G_FILE_TEST_EXISTS)) {
    gtk_target_list_add(targets, gdk_atom_intern_static_string("application/vnd.portal.filetransfer"), 0, 0);
    gtk_target_list_add(targets, gdk_atom_intern_static_string("application/vnd.portal.files"), 0, 0);
  }
  gtk_target_list_add_uri_targets(targets, 0);
  // Только «копировать»: при «переместить» программа-источник удалила бы свой файл.
  gtk_drag_dest_set(widget, static_cast<GtkDestDefaults>(GTK_DEST_DEFAULT_MOTION | GTK_DEST_DEFAULT_DROP), nullptr, 0,
                    GDK_ACTION_COPY);
  gtk_drag_dest_set_target_list(widget, targets);
  gtk_target_list_unref(targets);
  g_signal_connect(widget, "drag-motion", G_CALLBACK(OnDragMotion), nullptr);
  g_signal_connect(widget, "drag-leave", G_CALLBACK(OnDragLeave), nullptr);
  g_signal_connect(widget, "drag-data-received", G_CALLBACK(OnDragData), nullptr);
}

// Окно создано: крестик, уведомления, канал с приложением, приём перетащенных файлов.
inline void Attach(GtkWindow* window, FlView* view) {
  State& s = S();
  s.window = window;
  g_signal_connect(window, "delete-event", G_CALLBACK(OnDelete), nullptr);
  g_signal_connect(window, "destroy", G_CALLBACK(OnDestroy), nullptr);
  if (Bus() != nullptr) {
    g_dbus_connection_signal_subscribe(s.bus, nullptr, "org.freedesktop.Notifications", "ActionInvoked",
                                       "/org/freedesktop/Notifications", nullptr, G_DBUS_SIGNAL_FLAGS_NONE,
                                       OnAction, nullptr, nullptr);
  }
  FlEngine* engine = fl_view_get_engine(view);
  g_autoptr(FlStandardMethodCodec) codec = fl_standard_method_codec_new();
  s.channel = fl_method_channel_new(fl_engine_get_binary_messenger(engine), "netlyro/desktop",
                                    FL_METHOD_CODEC(codec));
  fl_method_channel_set_method_call_handler(s.channel, OnCall, nullptr, nullptr);
  DropTarget(GTK_WIDGET(view));
}

// Программу запустили снова, пока она работает (например, свёрнута в трей): показать окно.
inline bool Present() {
  if (S().window == nullptr) {
    return false;
  }
  ShowMain();
  return true;
}

// Одна копия программы — если есть сеанс D-Bus (без него, как раньше, каждая копия сама по себе).
inline GApplicationFlags AppFlags() {
  const gchar* address = g_getenv("DBUS_SESSION_BUS_ADDRESS");
  g_autofree gchar* bus_socket = g_build_filename(g_get_user_runtime_dir(), "bus", nullptr);
  const bool bus = (address != nullptr && address[0] != '\0') || g_file_test(bus_socket, G_FILE_TEST_EXISTS);
  return bus ? static_cast<GApplicationFlags>(0) : G_APPLICATION_NON_UNIQUE;
}

// Вторая копия с --minimized (автозапуск, когда программа уже работает) ничего не показывает.
inline bool SkipActivate(GApplication* application) {
  return g_application_get_is_remote(application) && StartHidden();
}

}  // namespace netlyro_desktop
