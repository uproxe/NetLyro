// NetLyro на Windows (файл в UTF-8 с BOM — так его читает компилятор MSVC): значок в области уведомлений (трее), «крестик — свернуть в трей», уведомления о
// сообщениях и звонках, одна запущенная копия программы, запуск свёрнутым (--minimized, для автозапуска),
// файлы, перетащенные в окно (OLE drag and drop).
//
// Подключается в runner/flutter_window.cpp и runner/main.cpp (tool/prepare.py). С приложением говорит по
// каналу netlyro/desktop (lib/core/desktop.dart). Подписи меню приходят из приложения в UTF-8 — в исходнике
// нет кириллицы, и кодировка файла для компилятора не важна.
#pragma once

#include <windows.h>
#include <ole2.h>
#include <shellapi.h>

#include <flutter/binary_messenger.h>
#include <flutter/encodable_value.h>
#include <flutter/method_channel.h>
#include <flutter/standard_method_codec.h>

#include <cwchar>
#include <memory>
#include <optional>
#include <string>
#include <utility>

#include "resource.h"

namespace netlyro_desktop {

using flutter::EncodableMap;
using flutter::EncodableValue;

constexpr UINT kTrayMessage = WM_APP + 77;
constexpr UINT kTrayId = 1;
constexpr UINT kMenuOpen = 1;
constexpr UINT kMenuQuit = 2;
constexpr wchar_t kWindowClass[] = L"FLUTTER_RUNNER_WIN32_WINDOW";
constexpr wchar_t kWindowTitle[] = L"NetLyro";
constexpr wchar_t kMutexName[] = L"Local\\NetLyro.Instance";

struct State {
  HWND hwnd = nullptr;
  // Значок в трее добавлен.
  bool tray = false;
  // Крестик прячет окно (включается из приложения, настройка «Сворачивать в трей при закрытии»).
  bool close_to_tray = false;
  // Выход по-настоящему: «Выйти» в меню значка, выход из Windows, установщик закрывает программу.
  bool quitting = false;
  std::wstring tip = L"NetLyro";
  std::wstring menu_open = L"NetLyro";
  std::wstring menu_quit = L"Exit";
  // Чат последнего уведомления — открыть по щелчку на нём.
  std::string click_chat;
  HICON small_icon = nullptr;
  HICON large_icon = nullptr;
  std::unique_ptr<flutter::MethodChannel<EncodableValue>> channel;
  // Приём перетащенных файлов: окно Flutter (или главное окно) и обработчик OLE.
  HWND drop_hwnd = nullptr;
  IDropTarget* drop = nullptr;
};

inline State& S() {
  static State state;
  return state;
}

// Вторая копия программы просит первую показать окно.
inline UINT ShowMessage() {
  static const UINT message = RegisterWindowMessageW(L"NetLyro.Show");
  return message;
}

// Проводник перезапустился — значок нужно добавить заново.
inline UINT TaskbarCreatedMessage() {
  static const UINT message = RegisterWindowMessageW(L"TaskbarCreated");
  return message;
}

inline std::wstring Wide(const std::string& s) {
  if (s.empty()) {
    return std::wstring();
  }
  const int n = MultiByteToWideChar(CP_UTF8, 0, s.data(), static_cast<int>(s.size()), nullptr, 0);
  if (n <= 0) {
    return std::wstring();
  }
  std::wstring w(static_cast<size_t>(n), L'\0');
  MultiByteToWideChar(CP_UTF8, 0, s.data(), static_cast<int>(s.size()), &w[0], n);
  return w;
}

inline void CopyText(wchar_t* dst, size_t capacity, const std::wstring& src) {
  wcsncpy_s(dst, capacity, src.c_str(), _TRUNCATE);
}

inline HICON LoadAppIcon(int cx, int cy) {
  return static_cast<HICON>(
      LoadImageW(GetModuleHandleW(nullptr), MAKEINTRESOURCEW(IDI_APP_ICON), IMAGE_ICON, cx, cy, 0));
}

inline void TrayBase(NOTIFYICONDATAW& d) {
  d.cbSize = sizeof(d);
  d.hWnd = S().hwnd;
  d.uID = kTrayId;
}

inline void TrayAdd() {
  State& s = S();
  if (s.hwnd == nullptr) {
    return;
  }
  if (s.small_icon == nullptr) {
    s.small_icon = LoadAppIcon(GetSystemMetrics(SM_CXSMICON), GetSystemMetrics(SM_CYSMICON));
  }
  NOTIFYICONDATAW d = {};
  TrayBase(d);
  d.uFlags = NIF_ICON | NIF_MESSAGE | NIF_TIP;
  d.uCallbackMessage = kTrayMessage;
  d.hIcon = s.small_icon;
  CopyText(d.szTip, _countof(d.szTip), s.tip);
  if (s.tray) {
    Shell_NotifyIconW(NIM_MODIFY, &d);
  } else {
    s.tray = Shell_NotifyIconW(NIM_ADD, &d) != FALSE;
  }
}

inline void TrayRemove() {
  State& s = S();
  if (!s.tray) {
    return;
  }
  NOTIFYICONDATAW d = {};
  TrayBase(d);
  Shell_NotifyIconW(NIM_DELETE, &d);
  s.tray = false;
}

inline void ShowMain() {
  HWND w = S().hwnd;
  if (w == nullptr) {
    return;
  }
  ShowWindow(w, IsIconic(w) ? SW_RESTORE : SW_SHOW);
  SetForegroundWindow(w);
}

inline void Quit() {
  State& s = S();
  s.quitting = true;
  if (s.hwnd != nullptr) {
    DestroyWindow(s.hwnd);
  }
}

// Уведомление Windows от значка в трее (в Windows 10 и 11 — всплывающее уведомление в углу экрана).
inline void Notify(const std::wstring& title, const std::wstring& body, const std::string& chat) {
  State& s = S();
  if (!s.tray) {
    TrayAdd();
  }
  if (!s.tray) {
    return;
  }
  if (s.large_icon == nullptr) {
    s.large_icon = LoadAppIcon(GetSystemMetrics(SM_CXICON), GetSystemMetrics(SM_CYICON));
  }
  NOTIFYICONDATAW d = {};
  TrayBase(d);
  d.uFlags = NIF_INFO;
  CopyText(d.szInfoTitle, _countof(d.szInfoTitle), title);
  CopyText(d.szInfo, _countof(d.szInfo), body);
  d.dwInfoFlags = NIIF_USER | NIIF_LARGE_ICON;
  d.hBalloonIcon = s.large_icon;
  s.click_chat = chat;
  Shell_NotifyIconW(NIM_MODIFY, &d);
}

inline void Menu() {
  State& s = S();
  HMENU menu = CreatePopupMenu();
  if (menu == nullptr) {
    return;
  }
  AppendMenuW(menu, MF_STRING, kMenuOpen, s.menu_open.c_str());
  AppendMenuW(menu, MF_SEPARATOR, 0, nullptr);
  AppendMenuW(menu, MF_STRING, kMenuQuit, s.menu_quit.c_str());
  SetMenuDefaultItem(menu, kMenuOpen, FALSE);
  POINT p = {};
  GetCursorPos(&p);
  // Без этого меню не закрывается щелчком мимо него.
  SetForegroundWindow(s.hwnd);
  const UINT cmd = static_cast<UINT>(
      TrackPopupMenu(menu, TPM_RETURNCMD | TPM_NONOTIFY | TPM_RIGHTBUTTON, p.x, p.y, 0, s.hwnd, nullptr));
  PostMessageW(s.hwnd, WM_NULL, 0, 0);
  DestroyMenu(menu);
  if (cmd == kMenuOpen) {
    ShowMain();
  } else if (cmd == kMenuQuit) {
    Quit();
  }
}

inline void DropRevoke();

// Сообщения окна — раньше Flutter: крестик, значок в трее, просьба второй копии показать окно.
inline std::optional<LRESULT> Handle(HWND hwnd, UINT message, WPARAM wparam, LPARAM lparam) {
  State& s = S();
  if (message == ShowMessage()) {
    ShowMain();
    return 0;
  }
  if (message == TaskbarCreatedMessage()) {
    if (s.tray) {
      s.tray = false;
      TrayAdd();
    }
    return std::nullopt;
  }
  switch (message) {
    case kTrayMessage:
      switch (LOWORD(lparam)) {
        case WM_LBUTTONUP:
        case WM_LBUTTONDBLCLK:
          ShowMain();
          break;
        case WM_RBUTTONUP:
        case WM_CONTEXTMENU:
          Menu();
          break;
        case NIN_BALLOONUSERCLICK:
          ShowMain();
          if (s.channel) {
            s.channel->InvokeMethod(
                "open", std::make_unique<EncodableValue>(EncodableMap{
                            {EncodableValue("chat"), EncodableValue(s.click_chat)},
                        }));
          }
          break;
        default:
          break;
      }
      return 0;
    case WM_CLOSE:
      if (s.close_to_tray && s.tray && !s.quitting) {
        ShowWindow(hwnd, SW_HIDE);
        return 0;
      }
      break;
    case WM_QUERYENDSESSION:
      // Выход из Windows или установщик обновления закрывает программу — тогда закрыться по-настоящему.
      s.quitting = true;
      break;
    case WM_DESTROY:
      TrayRemove();
      DropRevoke();
      break;
    default:
      break;
  }
  return std::nullopt;
}

inline std::string Text(const EncodableMap* args, const char* key) {
  if (args == nullptr) {
    return std::string();
  }
  auto it = args->find(EncodableValue(key));
  if (it == args->end()) {
    return std::string();
  }
  const auto* v = std::get_if<std::string>(&it->second);
  return v != nullptr ? *v : std::string();
}

inline bool Flag(const EncodableMap* args, const char* key) {
  if (args == nullptr) {
    return false;
  }
  auto it = args->find(EncodableValue(key));
  if (it == args->end()) {
    return false;
  }
  const auto* v = std::get_if<bool>(&it->second);
  return v != nullptr && *v;
}

// ----- файлы, перетащенные в окно -----

inline std::string Utf8(const std::wstring& w) {
  if (w.empty()) {
    return std::string();
  }
  const int n = WideCharToMultiByte(CP_UTF8, 0, w.data(), static_cast<int>(w.size()), nullptr, 0, nullptr, nullptr);
  if (n <= 0) {
    return std::string();
  }
  std::string s(static_cast<size_t>(n), '\0');
  WideCharToMultiByte(CP_UTF8, 0, w.data(), static_cast<int>(w.size()), &s[0], n, nullptr, nullptr);
  return s;
}

inline void Emit(const char* method, std::unique_ptr<EncodableValue> args = nullptr) {
  State& s = S();
  if (s.channel) {
    s.channel->InvokeMethod(method, std::move(args));
  }
}

// Файлы из Проводника и других программ (формат CF_HDROP). Только «копировать»: при «переместить» источник
// удалил бы свой файл.
class FileDrop : public IDropTarget {
 public:
  HRESULT STDMETHODCALLTYPE QueryInterface(REFIID riid, void** object) override {
    if (object == nullptr) {
      return E_POINTER;
    }
    if (IsEqualIID(riid, __uuidof(IUnknown)) || IsEqualIID(riid, __uuidof(IDropTarget))) {
      *object = static_cast<IDropTarget*>(this);
      AddRef();
      return S_OK;
    }
    *object = nullptr;
    return E_NOINTERFACE;
  }

  ULONG STDMETHODCALLTYPE AddRef() override { return static_cast<ULONG>(InterlockedIncrement(&refs_)); }

  ULONG STDMETHODCALLTYPE Release() override {
    const LONG left = InterlockedDecrement(&refs_);
    if (left == 0) {
      delete this;
    }
    return static_cast<ULONG>(left);
  }

  HRESULT STDMETHODCALLTYPE DragEnter(IDataObject* data, DWORD, POINTL, DWORD* effect) override {
    FORMATETC format = {CF_HDROP, nullptr, DVASPECT_CONTENT, -1, TYMED_HGLOBAL};
    files_ = data != nullptr && data->QueryGetData(&format) == S_OK;
    *effect = files_ ? DROPEFFECT_COPY : DROPEFFECT_NONE;
    if (files_) {
      Emit("dragEnter");
    }
    return S_OK;
  }

  HRESULT STDMETHODCALLTYPE DragOver(DWORD, POINTL, DWORD* effect) override {
    *effect = files_ ? DROPEFFECT_COPY : DROPEFFECT_NONE;
    return S_OK;
  }

  HRESULT STDMETHODCALLTYPE DragLeave() override {
    if (files_) {
      Emit("dragLeave");
    }
    files_ = false;
    return S_OK;
  }

  HRESULT STDMETHODCALLTYPE Drop(IDataObject* data, DWORD, POINTL, DWORD* effect) override {
    const bool files = files_;
    files_ = false;
    *effect = DROPEFFECT_NONE;
    FORMATETC format = {CF_HDROP, nullptr, DVASPECT_CONTENT, -1, TYMED_HGLOBAL};
    STGMEDIUM medium = {};
    if (!files || data == nullptr || FAILED(data->GetData(&format, &medium))) {
      Emit("dragLeave");
      return S_OK;
    }
    flutter::EncodableList paths;
    HDROP drop = static_cast<HDROP>(GlobalLock(medium.hGlobal));
    if (drop != nullptr) {
      const UINT count = DragQueryFileW(drop, 0xFFFFFFFF, nullptr, 0);
      for (UINT i = 0; i < count; ++i) {
        const UINT length = DragQueryFileW(drop, i, nullptr, 0);
        if (length == 0) {
          continue;
        }
        std::wstring path(static_cast<size_t>(length) + 1, L'\0');
        const UINT got = DragQueryFileW(drop, i, &path[0], length + 1);
        path.resize(got);
        if (!path.empty()) {
          paths.push_back(EncodableValue(Utf8(path)));
        }
      }
      GlobalUnlock(medium.hGlobal);
    }
    ReleaseStgMedium(&medium);
    *effect = DROPEFFECT_COPY;
    Emit("drop", std::make_unique<EncodableValue>(EncodableMap{
                     {EncodableValue("paths"), EncodableValue(paths)},
                 }));
    return S_OK;
  }

 private:
  LONG refs_ = 1;
  bool files_ = false;
};

// Принимать файлы окном Flutter (оно занимает всё окно); не вышло — главным окном.
inline void DropRegister(HWND hwnd, HWND view) {
  State& s = S();
  if (FAILED(OleInitialize(nullptr))) {
    return;
  }
  FileDrop* target = new FileDrop();
  for (HWND w : {view, hwnd}) {
    if (w != nullptr && SUCCEEDED(RegisterDragDrop(w, target))) {
      s.drop_hwnd = w;
      s.drop = target;
      return;
    }
  }
  target->Release();
}

inline void DropRevoke() {
  State& s = S();
  if (s.drop == nullptr) {
    return;
  }
  RevokeDragDrop(s.drop_hwnd);
  s.drop->Release();
  s.drop = nullptr;
  s.drop_hwnd = nullptr;
}

// Окно создано: канал с приложением, приём перетащенных файлов.
inline void Attach(HWND hwnd, HWND view, flutter::BinaryMessenger* messenger) {
  State& s = S();
  s.hwnd = hwnd;
  TaskbarCreatedMessage();
  s.channel = std::make_unique<flutter::MethodChannel<EncodableValue>>(
      messenger, "netlyro/desktop", &flutter::StandardMethodCodec::GetInstance());
  s.channel->SetMethodCallHandler(
      [](const flutter::MethodCall<EncodableValue>& call,
         std::unique_ptr<flutter::MethodResult<EncodableValue>> result) {
        State& st = S();
        const auto* args = std::get_if<EncodableMap>(call.arguments());
        const std::string& method = call.method_name();
        if (method == "setup") {
          st.close_to_tray = Flag(args, "close_to_tray");
          const std::string tip_text = Text(args, "tip");
          const std::string open_text = Text(args, "open");
          const std::string quit_text = Text(args, "quit");
          if (!tip_text.empty()) {
            st.tip = Wide(tip_text);
          }
          if (!open_text.empty()) {
            st.menu_open = Wide(open_text);
          }
          if (!quit_text.empty()) {
            st.menu_quit = Wide(quit_text);
          }
          TrayAdd();
          result->Success(EncodableValue(st.tray));
        } else if (method == "notify") {
          Notify(Wide(Text(args, "title")), Wide(Text(args, "body")), Text(args, "chat"));
          result->Success();
        } else if (method == "show") {
          ShowMain();
          result->Success();
        } else if (method == "active") {
          HWND w = st.hwnd;
          const bool active =
              w != nullptr && IsWindowVisible(w) && !IsIconic(w) && GetForegroundWindow() == w;
          result->Success(EncodableValue(active));
        } else {
          result->NotImplemented();
        }
      });
  DropRegister(hwnd, view);
}

// Запуск свёрнутым в трей (автозапуск вместе с Windows).
inline bool StartHidden() {
  return std::wcsstr(GetCommandLineW(), L"--minimized") != nullptr;
}

// Программа уже запущена: показать её окно (если это не автозапуск) и выйти.
inline bool AnotherInstance() {
  HANDLE mutex = CreateMutexW(nullptr, FALSE, kMutexName);
  if (mutex == nullptr || GetLastError() != ERROR_ALREADY_EXISTS) {
    return false;  // мьютекс остаётся открытым, пока программа работает
  }
  CloseHandle(mutex);
  if (!StartHidden()) {
    HWND w = FindWindowW(kWindowClass, kWindowTitle);
    if (w != nullptr) {
      DWORD pid = 0;
      GetWindowThreadProcessId(w, &pid);
      AllowSetForegroundWindow(pid);
      PostMessageW(w, ShowMessage(), 0, 0);
    }
  }
  return true;
}

}  // namespace netlyro_desktop
