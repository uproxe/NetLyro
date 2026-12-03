#!/usr/bin/env bash
# Установка сервера NetLyro на Debian и Ubuntu (подойдёт любой Linux с systemd).
#
#   sudo ./install.sh                         последняя версия с GitHub, затем мастер настройки
#   sudo ./install.sh --version 0.6.0         нужная версия
#   sudo ./install.sh --binary ./netlyro-server-0.6.0-linux-amd64   из готового файла
#   sudo ./install.sh --coturn                ещё и Coturn на этой же машине (вместо встроенного TURN)
#   sudo ./install.sh --uninstall [--purge]   удалить (с --purge — вместе с аккаунтами и настройками)
#
# Повторный запуск на уже установленном сервере — обновление: заменяется только файл программы, настройки и
# база остаются. Мастер без вопросов (для автоматической установки): параметры — в NETLYRO_SETUP, пароль
# администратора — в NETLYRO_ADMIN_PASSWORD, например
#   NETLYRO_SETUP="-yes -host chat.example.ru -tls acme -registration invite -admin admin -turn builtin"
#
# Что делает: пользователь netlyro без входа в систему; программа — /usr/local/bin/netlyro-server; данные —
# /var/lib/netlyro (доступ только у netlyro); служба systemd с ограничениями и правом слушать порты ниже
# 1024 без root; очереди UDP-сокетов 4 МБ (TURN на слабом VPS не теряет пакеты); правила ufw, если он включён.
set -euo pipefail

REPO=uproxe/NetLyro
BIN=/usr/local/bin/netlyro-server
DATA=/var/lib/netlyro
UNIT=/etc/systemd/system/netlyro.service
SYSCTL=/etc/sysctl.d/90-netlyro.conf

say() { printf '%s\n' "$*"; }
die() { printf 'Ошибка: %s\n' "$*" >&2; exit 1; }

VERSION="" BINARY="" COTURN=0 UNINSTALL=0 PURGE=0
while [ $# -gt 0 ]; do
  case "$1" in
    --version) VERSION=${2:?нужен номер версии}; shift 2 ;;
    --binary) BINARY=${2:?нужен путь к файлу}; shift 2 ;;
    --coturn) COTURN=1; shift ;;
    --uninstall) UNINSTALL=1; shift ;;
    --purge) PURGE=1; shift ;;
    -h|--help) sed -n '2,19p' "$0" | sed 's/^# \{0,1\}//'; exit 0 ;;
    *) die "непонятный параметр $1 (см. --help)" ;;
  esac
done

[ "$(id -u)" = 0 ] || die "запустите от root: sudo $0"
SYSTEMD=0
if command -v systemctl >/dev/null && [ -d /run/systemd/system ]; then SYSTEMD=1; fi

# ---------- удаление ----------
if [ $UNINSTALL = 1 ]; then
  if [ $SYSTEMD = 1 ] && systemctl list-unit-files netlyro.service >/dev/null 2>&1; then
    systemctl disable --now netlyro.service 2>/dev/null || true
  fi
  rm -f "$UNIT" "$BIN" "$SYSCTL"
  [ $SYSTEMD = 1 ] && systemctl daemon-reload
  if [ $PURGE = 1 ]; then
    rm -rf "$DATA"
    id netlyro >/dev/null 2>&1 && userdel netlyro 2>/dev/null || true
    say "NetLyro удалён вместе с данными."
  else
    say "NetLyro удалён. Аккаунты и настройки остались в $DATA (удалить: $0 --uninstall --purge)."
  fi
  say "Правила брандмауэра для портов NetLyro, если они были, удалите вручную (ufw status numbered)."
  exit 0
fi

# ---------- программа ----------
case "$(uname -m)" in
  x86_64|amd64) ARCH=amd64 ;;
  aarch64|arm64) ARCH=arm64 ;;
  *) die "архитектура $(uname -m) не поддерживается (нужна x86-64 или ARM64)" ;;
esac

fetch() { # адрес, файл
  if command -v curl >/dev/null; then curl -fsSL --retry 3 -o "$2" "$1"
  elif command -v wget >/dev/null; then wget -q -O "$2" "$1"
  else die "нужен curl или wget (apt-get install curl)"; fi
}

TMP=$(mktemp -d)
trap 'rm -rf "$TMP"' EXIT
if [ -z "$BINARY" ]; then
  if [ -z "$VERSION" ]; then
    # Последний выпуск, включая предварительные.
    fetch "https://api.github.com/repos/$REPO/releases?per_page=1" "$TMP/rel.json"
    VERSION=$(sed -n 's/.*"tag_name": *"v\{0,1\}\([^"]*\)".*/\1/p' "$TMP/rel.json" | head -1)
    [ -n "$VERSION" ] || die "не удалось узнать последнюю версию — укажите --version или --binary"
  fi
  NAME="netlyro-server-$VERSION-linux-$ARCH"
  say "Скачиваю NetLyro $VERSION ($ARCH)…"
  fetch "https://github.com/$REPO/releases/download/v$VERSION/$NAME" "$TMP/$NAME"
  fetch "https://github.com/$REPO/releases/download/v$VERSION/SHA256SUMS" "$TMP/SHA256SUMS"
  (cd "$TMP" && grep " $NAME\$" SHA256SUMS | sha256sum -c --quiet -) || die "контрольная сумма не совпала"
  BINARY="$TMP/$NAME"
fi
[ -f "$BINARY" ] || die "нет файла $BINARY"
chmod +x "$BINARY"
NEWVER=$("$BINARY" version 2>/dev/null | awk '{print $2}') || die "$BINARY не запускается на этой системе"

if [ -f "$BIN" ] && [ -f "$DATA/config.json" ]; then
  # ---------- обновление ----------
  OLD=$("$BIN" version 2>/dev/null | awk '{print $2}') || OLD="?"
  say "Обновление NetLyro $OLD → $NEWVER (настройки и база сохраняются)."
  [ $SYSTEMD = 1 ] && systemctl stop netlyro.service 2>/dev/null || true
  install -m 0755 "$BINARY" "$BIN"
  if [ $SYSTEMD = 1 ] && [ -f "$UNIT" ]; then
    systemctl start netlyro.service
    sleep 2
    systemctl is-active --quiet netlyro.service || die "служба не запустилась: journalctl -u netlyro -n 50"
  fi
  say "Готово: NetLyro $NEWVER."
  exit 0
fi

# ---------- установка ----------
say "Установка NetLyro $NEWVER."
install -m 0755 "$BINARY" "$BIN"
if ! id netlyro >/dev/null 2>&1; then
  useradd --system --home-dir "$DATA" --no-create-home --shell /usr/sbin/nologin netlyro
fi
install -d -m 0700 -o netlyro -g netlyro "$DATA"

# Очереди UDP-сокетов: встроенный TURN не теряет пакеты, пока ждёт процессора (см. docs/RESOURCES.md).
printf 'net.core.rmem_max = 4194304\nnet.core.wmem_max = 4194304\n' > "$SYSCTL"
sysctl -q -p "$SYSCTL" || say "Не удалось применить $SYSCTL (в контейнере это нормально)."

if [ ! -f "$DATA/config.json" ]; then
  # shellcheck disable=SC2086 # параметры мастера намеренно разбиваются на слова
  "$BIN" setup -data "$DATA" ${NETLYRO_SETUP:-}
fi
chown -R netlyro:netlyro "$DATA"

# Внешний TURN на этой же машине: Coturn с настройками, которые подготовил мастер.
if [ $COTURN = 1 ]; then
  [ -f "$DATA/turnserver.conf.example" ] || die "мастер не подготовил настройки Coturn: выберите в нём внешний TURN"
  say "Устанавливаю Coturn…"
  DEBIAN_FRONTEND=noninteractive apt-get install -y -qq coturn >/dev/null
  install -m 0640 -o root -g turnserver "$DATA/turnserver.conf.example" /etc/turnserver.conf 2>/dev/null ||
    install -m 0644 "$DATA/turnserver.conf.example" /etc/turnserver.conf
  [ -f /etc/default/coturn ] && sed -i 's/^#\{0,1\}TURNSERVER_ENABLED=.*/TURNSERVER_ENABLED=1/' /etc/default/coturn
  [ $SYSTEMD = 1 ] && systemctl enable --now coturn >/dev/null 2>&1 && systemctl restart coturn
fi

# Служба systemd.
cat > "$UNIT" <<UNIT_EOF
# Сервер-координатор NetLyro (создано install.sh).
[Unit]
Description=Сервер NetLyro
After=network-online.target
Wants=network-online.target

[Service]
User=netlyro
Group=netlyro
ExecStart=$BIN -data $DATA
Restart=always
RestartSec=2
Environment=GOMEMLIMIT=96MiB
# Порт 443 без root.
AmbientCapabilities=CAP_NET_BIND_SERVICE
CapabilityBoundingSet=CAP_NET_BIND_SERVICE
NoNewPrivileges=yes
# Писать можно только в каталог данных.
ProtectSystem=strict
ReadWritePaths=$DATA
ProtectHome=yes
PrivateTmp=yes
PrivateDevices=yes
ProtectKernelTunables=yes
ProtectKernelModules=yes
ProtectKernelLogs=yes
ProtectControlGroups=yes
ProtectClock=yes
ProtectHostname=yes
RestrictAddressFamilies=AF_INET AF_INET6 AF_UNIX AF_NETLINK
RestrictNamespaces=yes
RestrictRealtime=yes
RestrictSUIDSGID=yes
LockPersonality=yes
MemoryDenyWriteExecute=yes
SystemCallArchitectures=native
UMask=0077
LimitNOFILE=65536

[Install]
WantedBy=multi-user.target
UNIT_EOF

# Порты — из настроек («Порты: 443/tcp, 3478/udp, …»).
PORTS=$(runuser -u netlyro -- "$BIN" info -data "$DATA" 2>/dev/null | sed -n 's/^Порты: //p' | tr -d ',') || PORTS=""
if command -v ufw >/dev/null && LC_ALL=C ufw status 2>/dev/null | grep -q "Status: active"; then
  for p in $PORTS; do ufw allow "${p/-/:}" >/dev/null && say "ufw: открыт $p"; done
fi

if [ $SYSTEMD = 1 ]; then
  systemctl daemon-reload
  systemctl enable --now netlyro.service >/dev/null 2>&1 || true
  sleep 2
  systemctl is-active --quiet netlyro.service || die "служба не запустилась: journalctl -u netlyro -n 50"
  say ""
  say "NetLyro $NEWVER работает и запускается вместе с системой."
else
  say ""
  say "systemd не найден — службу запустите сами: runuser -u netlyro -- $BIN -data $DATA"
fi
runuser -u netlyro -- "$BIN" info -data "$DATA" || true
say ""
say "Приглашение:        sudo -u netlyro netlyro-server invite"
say "Журнал:             journalctl -u netlyro -f"
say "Резервная копия:    sudo -u netlyro netlyro-server backup /var/lib/netlyro/backup.db"
say "Обновление:         запустите этот же установщик ещё раз"
if [ -n "$PORTS" ]; then
  say "Откройте порты, если перед сервером есть брандмауэр провайдера: $PORTS"
fi
