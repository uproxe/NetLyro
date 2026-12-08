; Установщик NetLyro для Windows (Inno Setup 6). Ставится для текущего пользователя — без прав
; администратора, в %LOCALAPPDATA%\Programs\NetLyro; ярлык в меню «Пуск», по желанию — на рабочем столе.
; Переписка и ключи лежат отдельно (%APPDATA%) — удаление программы их не трогает.
;
; Собирается в CI: NETLYRO_VERSION, NETLYRO_SRC (папка сборки), NETLYRO_ICON, NETLYRO_OUT — переменные окружения.

#define AppVersion GetEnv("NETLYRO_VERSION")
#define Src GetEnv("NETLYRO_SRC")

[Setup]
AppId={{6C3F6F7E-2B7A-4B57-9C1E-6E0B7C2D9A11}
AppName=NetLyro
AppVersion={#AppVersion}
AppVerName=NetLyro {#AppVersion}
AppPublisher=uproxe
AppPublisherURL=https://github.com/uproxe/NetLyro
AppSupportURL=https://github.com/uproxe/NetLyro/issues
DefaultDirName={autopf}\NetLyro
DefaultGroupName=NetLyro
DisableProgramGroupPage=yes
PrivilegesRequired=lowest
PrivilegesRequiredOverridesAllowed=dialog
OutputDir={#GetEnv("NETLYRO_OUT")}
OutputBaseFilename=NetLyro-{#AppVersion}-windows-x64-setup
Compression=lzma2/ultra64
SolidCompression=yes
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
SetupIconFile={#GetEnv("NETLYRO_ICON")}
UninstallDisplayIcon={app}\netlyro.exe
UninstallDisplayName=NetLyro
WizardStyle=modern
CloseApplications=yes
RestartApplications=no

[Languages]
Name: "ru"; MessagesFile: "compiler:Languages\Russian.isl"

[Tasks]
Name: "desktopicon"; Description: "{cm:CreateDesktopIcon}"; GroupDescription: "{cm:AdditionalIcons}"

[Files]
Source: "{#Src}\*"; DestDir: "{app}"; Flags: ignoreversion recursesubdirs createallsubdirs

[Icons]
Name: "{autoprograms}\NetLyro"; Filename: "{app}\netlyro.exe"
Name: "{autodesktop}\NetLyro"; Filename: "{app}\netlyro.exe"; Tasks: desktopicon

; «Запускать вместе с Windows» включается в настройках NetLyro (значение в HKCU\…\Run); при удалении
; программы оно убирается.
[Registry]
Root: HKCU; Subkey: "Software\Microsoft\Windows\CurrentVersion\Run"; ValueType: none; ValueName: "NetLyro"; Flags: dontcreatekey uninsdeletevalue

[Run]
Filename: "{app}\netlyro.exe"; Description: "{cm:LaunchProgram,NetLyro}"; Flags: nowait postinstall skipifsilent
