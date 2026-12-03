# Установка сервера NetLyro на Windows Server (2016 и новее) и Windows 10/11.
# Запускать в PowerShell от имени администратора:
#
#   .\install.ps1                                   последняя версия с GitHub, затем мастер настройки
#   .\install.ps1 -Version 0.6.0                    нужная версия
#   .\install.ps1 -Binary .\netlyro-server-0.6.0-windows-amd64.exe   из готового файла
#   .\install.ps1 -Uninstall [-Purge]               удалить (с -Purge — вместе с аккаунтами и настройками)
#
# Если PowerShell не разрешает запуск сценариев: powershell -ExecutionPolicy Bypass -File .\install.ps1
#
# Повторный запуск на уже установленном сервере — обновление: заменяется только файл программы, настройки и
# база остаются. Мастер без вопросов: параметры — в $env:NETLYRO_SETUP, пароль администратора — в
# $env:NETLYRO_ADMIN_PASSWORD.
#
# Что делает: программа — C:\Program Files\NetLyro\netlyro-server.exe; данные — C:\ProgramData\NetLyro (доступ
# только у системы и администраторов); служба Windows «NetLyro» с автозапуском и перезапуском при сбое; правила
# брандмауэра Windows для портов сервера.

[CmdletBinding()]
param(
    [string]$Version = "",
    [string]$Binary = "",
    [switch]$Uninstall,
    [switch]$Purge
)

$ErrorActionPreference = "Stop"
[Console]::OutputEncoding = [System.Text.Encoding]::UTF8

$Repo = "uproxe/NetLyro"
$Dir = Join-Path $env:ProgramFiles "NetLyro"
$Exe = Join-Path $Dir "netlyro-server.exe"
$Data = Join-Path $env:ProgramData "NetLyro"
$Service = "NetLyro"
$RulePrefix = "NetLyro"

function Say([string]$s) { Write-Host $s }
function Fail([string]$s) { Write-Host "Ошибка: $s" -ForegroundColor Red; exit 1 }

$admin = ([Security.Principal.WindowsPrincipal][Security.Principal.WindowsIdentity]::GetCurrent()).IsInRole(
    [Security.Principal.WindowsBuiltInRole]::Administrator)
if (-not $admin) { Fail "запустите PowerShell от имени администратора" }

function Remove-Rules {
    Get-NetFirewallRule -DisplayName "$RulePrefix *" -ErrorAction SilentlyContinue | Remove-NetFirewallRule
}

# ---------- удаление ----------
if ($Uninstall) {
    $svc = Get-Service $Service -ErrorAction SilentlyContinue
    if ($svc) {
        if ($svc.Status -ne "Stopped") { Stop-Service $Service -Force }
        sc.exe delete $Service | Out-Null
    }
    Remove-Rules
    Remove-Item -Recurse -Force $Dir -ErrorAction SilentlyContinue
    if ($Purge) {
        Remove-Item -Recurse -Force $Data -ErrorAction SilentlyContinue
        Say "NetLyro удалён вместе с данными."
    } else {
        Say "NetLyro удалён. Аккаунты и настройки остались в $Data (удалить: .\install.ps1 -Uninstall -Purge)."
    }
    exit 0
}

# ---------- программа ----------
$tmp = Join-Path ([IO.Path]::GetTempPath()) ("netlyro-" + [Guid]::NewGuid())
New-Item -ItemType Directory $tmp | Out-Null
try {
    if (-not $Binary) {
        [Net.ServicePointManager]::SecurityProtocol = [Net.SecurityProtocolType]::Tls12
        if (-not $Version) {
            # Последний выпуск, включая предварительные.
            $rel = Invoke-RestMethod "https://api.github.com/repos/$Repo/releases?per_page=1" -UseBasicParsing
            $Version = "$($rel[0].tag_name)".TrimStart("v")
            if (-not $Version) { Fail "не удалось узнать последнюю версию — укажите -Version или -Binary" }
        }
        $name = "netlyro-server-$Version-windows-amd64.exe"
        Say "Скачиваю NetLyro $Version…"
        $base = "https://github.com/$Repo/releases/download/v$Version"
        Invoke-WebRequest "$base/$name" -OutFile (Join-Path $tmp $name) -UseBasicParsing
        Invoke-WebRequest "$base/SHA256SUMS" -OutFile (Join-Path $tmp "SHA256SUMS") -UseBasicParsing
        $want = (Get-Content (Join-Path $tmp "SHA256SUMS") | Where-Object { $_ -match " $([regex]::Escape($name))$" }) -split " " | Select-Object -First 1
        $got = (Get-FileHash (Join-Path $tmp $name) -Algorithm SHA256).Hash.ToLower()
        if (-not $want -or $want.ToLower() -ne $got) { Fail "контрольная сумма не совпала" }
        $Binary = Join-Path $tmp $name
    }
    if (-not (Test-Path $Binary)) { Fail "нет файла $Binary" }
    Unblock-File $Binary -ErrorAction SilentlyContinue
    $newVer = ((& $Binary version) -split " ")[1]
    if (-not $newVer) { Fail "$Binary не запускается" }

    $svc = Get-Service $Service -ErrorAction SilentlyContinue
    if ((Test-Path $Exe) -and (Test-Path (Join-Path $Data "config.json")) -and $svc) {
        # ---------- обновление ----------
        $oldVer = ((& $Exe version) -split " ")[1]
        Say "Обновление NetLyro $oldVer → $newVer (настройки и база сохраняются)."
        if ($svc.Status -ne "Stopped") { Stop-Service $Service -Force }
        Copy-Item $Binary $Exe -Force
        Start-Service $Service
        Start-Sleep -Seconds 3
        if ((Get-Service $Service).Status -ne "Running") { Fail "служба не запустилась — журнал: Просмотр событий → Приложение" }
        Say "Готово: NetLyro $newVer."
        exit 0
    }

    # ---------- установка ----------
    Say "Установка NetLyro $newVer."
    New-Item -ItemType Directory -Force $Dir | Out-Null
    Copy-Item $Binary $Exe -Force
    New-Item -ItemType Directory -Force $Data | Out-Null
    # Данные (ключи, база, настройки) — только системе и администраторам.
    icacls $Data /inheritance:r /grant:r "*S-1-5-18:(OI)(CI)F" "*S-1-5-32-544:(OI)(CI)F" | Out-Null

    if (-not (Test-Path (Join-Path $Data "config.json"))) {
        $setupArgs = @("setup", "-data", $Data)
        if ($env:NETLYRO_SETUP) { $setupArgs += ($env:NETLYRO_SETUP -split "\s+" | Where-Object { $_ }) }
        & $Exe @setupArgs
        if ($LASTEXITCODE -ne 0) { Fail "мастер настройки не завершился" }
    }

    # Служба Windows: автозапуск, перезапуск при сбое.
    if (-not $svc) {
        New-Service -Name $Service -BinaryPathName "`"$Exe`" -data `"$Data`"" -DisplayName "NetLyro" `
            -Description "Сервер-координатор NetLyro" -StartupType Automatic | Out-Null
    }
    sc.exe failure $Service reset= 86400 actions= restart/5000/restart/5000/restart/30000 | Out-Null

    # Брандмауэр: порты из настроек («Порты: 443/tcp, 3478/udp, …»).
    Remove-Rules
    $info = & $Exe info -data $Data
    $ports = ($info | Where-Object { $_ -like "Порты:*" }) -replace "^Порты:\s*", "" -split ",\s*" | Where-Object { $_ }
    foreach ($p in $ports) {
        $num, $proto = $p -split "/"
        New-NetFirewallRule -DisplayName "$RulePrefix $p" -Direction Inbound -Action Allow -Protocol $proto.ToUpper() `
            -LocalPort $num -Program $Exe | Out-Null
        Say "Брандмауэр: открыт $p"
    }

    Start-Service $Service
    Start-Sleep -Seconds 3
    if ((Get-Service $Service).Status -ne "Running") { Fail "служба не запустилась — журнал: Просмотр событий → Приложение" }
    Say ""
    Say "NetLyro $newVer работает и запускается вместе с Windows."
    $info | ForEach-Object { Say $_ }
    Say ""
    Say "Приглашение:      & `"$Exe`" invite"
    Say "Резервная копия:  & `"$Exe`" backup C:\NetLyro-backup.db"
    Say "Обновление:       запустите этот же установщик ещё раз"
}
finally {
    Remove-Item -Recurse -Force $tmp -ErrorAction SilentlyContinue
}
