#!/usr/bin/env bash
# Испытание прямых соединений NetLyro в изолированных сетевых пространствах Linux (нужен root).
#
# Сеть:
#   «интернет» — мост в пространстве wan, сеть 11.0.0.0/24. Адреса не из частных диапазонов,
#   чтобы TURN работал с настройками по умолчанию (ретрансляция на частные адреса запрещена).
#   Сеть изолирована: из пространств имён наружу маршрута нет.
#     srv  11.0.0.1   — сервер NetLyro со встроенным TURN (systemd: 35 % ядра, 512 МБ, как слабый VPS)
#     pubA 11.0.0.11, pubB 11.0.0.12 — клиенты с «белыми» адресами
#     natA 11.0.0.21 ← lanA 10.1.0.2, natB 11.0.0.22 ← lanB 10.2.0.2 — клиенты за NAT
#   NAT «конусный» — MASQUERADE (порт сохраняется, STUN помогает пробить NAT), непрошеные входящие
#   отбрасываются, как на домашнем маршрутизаторе;
#   NAT «симметричный» — MASQUERADE --random-fully (новый порт на каждого адресата, нужен TURN).
#
# Сценарии:
#   1. прямое соединение: 20 сообщений и файл 1 ГБ;
#   2. оба за конусным NAT: сообщения и файл 100 МБ — ожидается пара через STUN (srflx/prflx);
#   3. оба за симметричным NAT: файл 1 ГБ через TURN, получатель аварийно завершается посередине
#      (kill -9) и после перезапуска продолжает с места обрыва;
#   4. симметричный NAT, у получателя на 12 секунд пропадает сеть посередине файла 300 МБ;
#   5. второе устройство alice: привязка по QR-коду и проверочному коду (дважды посреди неё у обоих
#      устройств рвётся связь с сервером — как при свёрнутом приложении), контакты из состояния
#      аккаунта, история переписки и Избранное (заметки, правка, сохранённое из переписки) от первого
#      устройства напрямую, затем переписка с двух устройств; файл в Избранное, когда второе устройство
#      уже на связи, — оно скачивает его само;
#   6. звонки: звонит на обоих устройствах alice, отвечает одно, второе перестаёт звонить; звук в обе
#      стороны; через TURN за симметричным NAT; у одного из собеседников на 5 секунд пропадает сеть
#      посреди разговора — звонок продолжается; отказ.
#
# Клиент — netlyro-peer на движке ядра (тот же код, что в приложениях, WebRTC — webrtc-rs).
set -euo pipefail

NL=${NL:-/tmp/nlp2p}
SRV=$NL/netlyro-server
PEER=$NL/netlyro-peer
PASS='пароль-испытания-p2p'
export NETLYRO_ADMIN_PASSWORD='очень-длинный-пароль-администратора'
RESULTS=$NL/results
mkdir -p "$RESULTS"

log() { echo "::notice::$*"; echo "=== $*"; }
fail() { echo "::error::$*"; exit 1; }

# ---------- сеть ----------

attach() { # пространство, адрес в «интернете»
  local ns=$1 ip=$2
  ip netns add "$ns"
  ip -n "$ns" link set lo up
  ip link add "w-$ns" type veth peer name "e-$ns"
  ip link set "w-$ns" netns wan
  ip link set "e-$ns" netns "$ns"
  ip -n "$ns" link set "e-$ns" name wan0
  ip -n "$ns" addr add "$ip/24" dev wan0
  ip -n "$ns" link set wan0 up
  ip -n wan link set "w-$ns" master br0
  ip -n wan link set "w-$ns" up
}

lan() { # маршрутизатор NAT, пространство клиента, сеть 10.x.0
  local nat=$1 ns=$2 net=$3
  ip netns add "$ns"
  ip -n "$ns" link set lo up
  ip link add "l-$ns" type veth peer name "r-$ns"
  ip link set "l-$ns" netns "$ns"
  ip link set "r-$ns" netns "$nat"
  ip -n "$ns" link set "l-$ns" name eth0
  ip -n "$ns" addr add "$net.2/24" dev eth0
  ip -n "$ns" link set eth0 up
  ip -n "$ns" route add default via "$net.1"
  ip -n "$nat" link set "r-$ns" name lan0
  ip -n "$nat" addr add "$net.1/24" dev lan0
  ip -n "$nat" link set lan0 up
  ip netns exec "$nat" sysctl -qw net.ipv4.ip_forward=1
}

nat_mode() { # cone | symmetric
  for n in natA natB; do
    ip netns exec "$n" iptables -t nat -F POSTROUTING
    # Как у домашнего маршрутизатора: непрошеные входящие отбрасываются. Иначе Linux заводит запись
    # conntrack на первый же «встречный» пакет собеседника, и при выходе NAT меняет порт — пробить NAT нельзя.
    ip netns exec "$n" iptables -F INPUT
    ip netns exec "$n" iptables -A INPUT -i wan0 -m conntrack --ctstate NEW -j DROP
    if [ "$1" = symmetric ]; then
      ip netns exec "$n" iptables -t nat -A POSTROUTING -o wan0 -j MASQUERADE --random-fully
    else
      ip netns exec "$n" iptables -t nat -A POSTROUTING -o wan0 -j MASQUERADE
    fi
    ip netns exec "$n" conntrack -F >/dev/null 2>&1 || true
  done
  log "NAT: $1"
}

setup_net() {
  ip netns add wan
  ip -n wan link set lo up
  ip -n wan link add br0 type bridge
  ip -n wan link set br0 up
  attach srv 11.0.0.1
  attach pubA 11.0.0.11
  attach pubB 11.0.0.12
  attach natA 11.0.0.21
  attach natB 11.0.0.22
  lan natA lanA 10.1.0
  lan natB lanB 10.2.0
  nat_mode cone
  ip netns exec lanA ping -c1 -W2 11.0.0.1 >/dev/null || fail "lanA не видит сервер"
  ip netns exec pubB ping -c1 -W2 11.0.0.11 >/dev/null || fail "pubB не видит pubA"
  if ip netns exec lanA ping -c1 -W1 10.2.0.2 >/dev/null 2>&1; then fail "сети за NAT не должны видеть друг друга"; fi
  log "сеть готова"
}

# ---------- сервер ----------

start_server() {
  # Очередь UDP-сокетов до 4 МБ — так настроит систему установщик (этап 7): TURN на слабом VPS
  # не теряет пакеты, пока ждёт процессора.
  sysctl -qw net.core.rmem_max=4194304 net.core.wmem_max=4194304
  ip netns exec srv "$SRV" setup -data "$NL/srv" -yes -host 11.0.0.1 -listen 11.0.0.1:8443 -tls self \
    -registration open -admin admin -turn builtin -turn-public-ip 11.0.0.1
  systemd-run --unit=nlp2p -p CPUQuota=35% -p MemoryMax=512M -E GOMEMLIMIT=64MiB \
    ip netns exec srv "$SRV" -data "$NL/srv"
  for _ in $(seq 1 50); do
    FP=$(ip netns exec srv "$SRV" info -data "$NL/srv" 2>/dev/null | sed -n 's/^Отпечаток сертификата: //p') || true
    if [ -n "${FP:-}" ] && ip netns exec pubA bash -c 'exec 3<>/dev/tcp/11.0.0.1/8443' 2>/dev/null; then break; fi
    sleep 0.2
  done
  [ -n "${FP:-}" ] || fail "сервер не запустился"
  export FP
  log "сервер запущен, отпечаток $FP"
}

server_pid() { systemctl show -p MainPID --value nlp2p; }

# Потери UDP в очередях сокетов (RcvbufErrors + SndbufErrors) по пространствам имён.
udp_drops() { # файл
  for ns in lanA lanB srv; do
    printf '%s ' "$ns"
    ip netns exec "$ns" awk '/^Udp:/{n++; if(n==1){for(i=1;i<=NF;i++)h[i]=$i} else {for(i=1;i<=NF;i++) if(h[i]=="RcvbufErrors"||h[i]=="SndbufErrors"||h[i]=="InErrors") s[h[i]]=$i}} END{print s["InErrors"]+0, s["RcvbufErrors"]+0, s["SndbufErrors"]+0}' /proc/net/snmp
  done > "$1"
}

# Замер процессора и памяти сервера раз в секунду (пока существует файл-флаг).
sample_server() { # файл результата
  local out=$1 pid
  pid=$(server_pid)
  touch "$NL/sampling"
  python3 - "$pid" "$out" "$NL/sampling" <<'PY' &
import os, sys, time, json
pid, out, flag = sys.argv[1], sys.argv[2], sys.argv[3]
hz = os.sysconf("SC_CLK_TCK")
def cpu():
    f = open(f"/proc/{pid}/stat").read().rsplit(")", 1)[1].split()
    return int(f[11]) + int(f[12])
def rss():
    for l in open(f"/proc/{pid}/status"):
        if l.startswith("VmRSS:"):
            return int(l.split()[1]) / 1024
def udp_drops():
    # /proc/<pid>/net/snmp — счётчики сетевого пространства сервера
    rows = [l.split() for l in open(f"/proc/{pid}/net/snmp") if l.startswith("Udp:")]
    h, v = rows[0], rows[1]
    return int(v[h.index("RcvbufErrors")]) + int(v[h.index("SndbufErrors")])
drops0 = udp_drops()
samples, prev, t0 = [], cpu(), time.time()
while os.path.exists(flag):
    time.sleep(1)
    c = cpu()
    samples.append({"cpu": (c - prev) / hz * 100, "rss": rss()})
    prev = c
json.dump({"seconds": round(time.time() - t0), "cpu_avg": round(sum(s["cpu"] for s in samples) / max(len(samples), 1), 1),
           "cpu_max": round(max([s["cpu"] for s in samples] or [0]), 1),
           "rss_max_mb": round(max([s["rss"] for s in samples] or [0]), 1),
           "udp_queue_drops": udp_drops() - drops0}, open(out, "w"))
PY
  SAMPLER=$!
}
stop_sampling() { rm -f "$NL/sampling"; wait "$SAMPLER" || true; }

# ---------- клиенты ----------

register() { # пространство, логин
  ip netns exec "$1" "$PEER" register --server 11.0.0.1:8443 --fp "$FP" --data "$NL/u/$2" --login "$2" --password "$PASS" --name "$2"
}

run_peer() { # пространство, логин, собеседник, отчёт, остальные параметры…
  local ns=$1 me=$2 peer=$3 rep=$4
  shift 4
  exec ip netns exec "$ns" "$PEER" run --server 11.0.0.1:8443 --fp "$FP" --data "$NL/u/$me" --password "$PASS" \
    --peer "$peer" --download "$NL/u/$me/dl" --timeout 900 --report "$rep" "$@" >"$rep.out" 2>"$rep.log"
}

part_size() { # логин получателя
  local f
  f=$(ls "$NL/u/$1/dl"/.*.netlyro.part 2>/dev/null | head -1) || true
  [ -n "$f" ] && stat -c %s "$f" || echo 0
}

wait_part() { # логин, байт, тайм-аут (с)
  for _ in $(seq 1 $(( $3 * 5 ))); do
    [ "$(part_size "$1")" -ge "$2" ] && return 0
    sleep 0.2
  done
  return 1
}

check_file() { # логин получателя, исходный файл
  local got
  got=$(ls "$NL/u/$1/dl"/ 2>/dev/null | grep -v '^\.' | head -1) || true
  [ -n "$got" ] || fail "$1: файл не сохранён"
  [ "$(sha256sum < "$NL/u/$1/dl/$got")" = "$(sha256sum < "$2")" ] || fail "$1: SHA-256 не совпал с исходным"
  echo "SHA-256 совпал: $got"
  rm -f "$NL/u/$1/dl/$got"
}

jq_ok() { python3 -c "import json,sys; r=json.load(open(sys.argv[1])); sys.exit(0 if r['ok'] else 1)" "$1"; }

pair_of() { # отчёт → «local↔remote» первого соединения
  python3 -c "import json,sys; c=json.load(open(sys.argv[1]))['connections']; print(','.join(x['local']+'↔'+x['remote'] for x in c))" "$1"
}

show() { # имя, отчёт
  echo "----- $1"; cat "$2.out" || true; echo "----- журнал $1"; tail -40 "$2.log" || true
}

wait_pair() { # pid1 pid2 имя1 отчёт1 имя2 отчёт2
  local rc=0
  wait "$1" || rc=1
  wait "$2" || rc=1
  if [ $rc -ne 0 ]; then show "$3" "$4"; show "$5" "$6"; fail "сценарий не прошёл"; fi
}

# ---------- сценарии ----------

scenario_direct() {
  log "Сценарий 1: прямое соединение, 20 сообщений, файл 1 ГБ"
  register pubA alice; register pubB bob
  run_peer pubB bob alice "$RESULTS/1-bob.json" --expect-messages 20 --expect-file & local b=$!
  run_peer pubA alice bob "$RESULTS/1-alice.json" --send-messages 20 --send-file "$NL/big.bin" & local a=$!
  wait_pair $a $b alice "$RESULTS/1-alice.json" bob "$RESULTS/1-bob.json"
  check_file bob "$NL/big.bin"
  local p; p=$(pair_of "$RESULTS/1-bob.json"); echo "пара: $p"
  [[ -n "$p" && "$p" != *relay* ]] || fail "ожидалось прямое соединение без TURN, получено $p"
}

# Обрыв связи посреди привязки: дождаться кода (файл from), разорвать все соединения с сервером в
# пространстве pubA (там оба устройства alice) и только потом передать код дальше (в файл to).
drop_then_pass() {
  local from=$1 to=$2 i left
  for i in $(seq 1 900); do [ -s "$from" ] && break; sleep 0.2; done
  [ -s "$from" ] || return 0
  ip netns exec pubA ss -K dst 11.0.0.1 dport = :8443 >/dev/null 2>&1 || true
  left=$( (ip netns exec pubA ss -tnH state established dst 11.0.0.1 dport = :8443 2>/dev/null || true) | wc -l)
  if [ "$left" -gt 0 ]; then
    echo "::warning::ss -K не разорвал соединения (ядро без INET_DIAG_DESTROY?) — обрыв при привязке не проверен"
  else
    echo "соединения с сервером в pubA разорваны"
  fi
  sleep 5
  mv "$from" "$to"
}

scenario_devices() {
  log "Сценарий 5: второе устройство alice — привязка, контакты, история, Избранное (заметки и файл) и аватарка от своего устройства, переписка с двух устройств"
  local q=$NL/link.qr c=$NL/link.code stop=$NL/link.stop
  rm -f "$q" "$c" "$stop" "$q.src" "$c.src"
  # Файл для Избранного (3 МБ) и «аватарка» (для ядра достаточно заголовка JPEG).
  head -c 3145728 /dev/urandom > "$NL/saved.bin"
  { printf '\xff\xd8\xff\xe0'; head -c 20000 /dev/urandom; } > "$NL/avatar.jpg"
  # Первое устройство подтверждает новое и остаётся в сети, пока новое не получит историю.
  # Перед этим оно пишет три заметки в Избранное (первую правит), сохраняет туда одно сообщение переписки,
  # кладёт файл и ставит аватарку.
  run_peer pubA alice bob "$RESULTS/5-alice-approve.json" --approve-qr "$q" --approve-code "$c.src" --stop-file "$stop" \
    --notes 3 --saved-file "$NL/saved.bin" --avatar "$NL/avatar.jpg" & local a=$!
  ip netns exec pubA "$PEER" link --server 11.0.0.1:8443 --fp "$FP" --data "$NL/u/alice2" --login alice \
    --password "$PASS" --name alice2 --qr-file "$q.src" --code-file "$c" --peer bob --expect-history 21 --expect-notes 4 --expect-saved-files 1 --expect-own-avatar --timeout 300 \
    --report "$RESULTS/5-alice2-link.json" >"$RESULTS/5-alice2-link.json.out" 2>"$RESULTS/5-alice2-link.json.log" & local n=$!
  { drop_then_pass "$q.src" "$q"; drop_then_pass "$c.src" "$c"; } & local drops=$!
  if ! wait $n; then
    touch "$stop"; wait $a || true
    show alice "$RESULTS/5-alice-approve.json"; show alice2 "$RESULTS/5-alice2-link.json"
    fail "привязка устройства или синхронизация истории не прошла"
  fi
  wait $drops || true
  touch "$stop"
  wait $a || { show alice "$RESULTS/5-alice-approve.json"; fail "первое устройство не завершило подтверждение"; }
  python3 - "$RESULTS/5-alice2-link.json" "$RESULTS/5-alice-approve.json" "$NL/saved.bin" <<'PY'
import hashlib, json, sys
r = json.load(open(sys.argv[1]))
first = json.load(open(sys.argv[2]))
assert r["linked"] and r["contacts_synced"] and r["history"] >= 21, r
assert r["notes"] >= 4 and r["notes_edited"], r
# Файл Избранного скачан со своего устройства и расшифровывается в исходный.
sha = lambda p: hashlib.sha256(open(p, "rb").read()).hexdigest()
assert r["saved_files"] >= 1 and r["saved_export"], r
assert sha(r["saved_export"]) == sha(sys.argv[3]), "файл Избранного не совпал с исходным"
# Своя аватарка — та же, что поставлена на первом устройстве.
assert first["avatar"] and r["own_avatar"] == first["avatar"], (first.get("avatar"), r.get("own_avatar"))
print("Избранное: файл 3 МБ скачан со своего устройства и совпал с исходным; аватарка пришла журналом")
print(f"привязка пережила обрывы связи с сервером: переподключений нового устройства {r['link_reconnects']}")
print(f"привязка за {r['link_seconds']:.1f} с, контакты получены, история: {r['history']} сообщений за {r['history_seconds']:.1f} с")
PY
  # Переписка: bob пишет обоим устройствам alice, alice2 отвечает, первое устройство видит ответ синхронизацией.
  local s2=$NL/phase5.stop
  rm -f "$s2"
  run_peer pubB bob alice "$RESULTS/5-bob.json" --send-messages 5 --tag B5 --expect-messages 3 --expect-tag A3 --stop-file "$s2" \
    --expect-peer-avatar & local b=$!
  run_peer pubA alice2 bob "$RESULTS/5-alice2.json" --send-messages 3 --tag A3 --expect-messages 5 --expect-tag B5 --stop-file "$s2" & local n2=$!
  run_peer pubA alice bob "$RESULTS/5-alice.json" --expect-messages 5 --expect-tag B5 --expect-own 3 --own-tag A3 & local a2=$!
  if ! wait $a2; then
    touch "$s2"; wait $b || true; wait $n2 || true
    show alice "$RESULTS/5-alice.json"; show alice2 "$RESULTS/5-alice2.json"; show bob "$RESULTS/5-bob.json"
    fail "первое устройство не получило сообщения собеседника или свои с другого устройства"
  fi
  touch "$s2"
  wait_pair $b $n2 bob "$RESULTS/5-bob.json" alice2 "$RESULTS/5-alice2.json"
  python3 - "$RESULTS/5-bob.json" "$RESULTS/5-alice-approve.json" <<'PY'
import json, sys
b, a = json.load(open(sys.argv[1])), json.load(open(sys.argv[2]))
assert b["peer_avatar"] and b["peer_avatar"] == a["avatar"], (b.get("peer_avatar"), a.get("avatar"))
print("аватарка alice дошла до bob напрямую, без сервера")
PY
  echo "переписка с двух устройств: bob → оба устройства alice, alice2 → bob, alice видит ответ alice2"

  # Избранное, как им пользуются каждый день: оба устройства уже на связи, alice кладёт файл — alice2
  # скачивает его сам (автоскачивание включено по умолчанию).
  head -c 2097152 /dev/urandom > "$NL/saved2.bin"
  local s3=$NL/phase5c.stop
  rm -f "$s3"
  run_peer pubA alice bob "$RESULTS/5c-alice.json" --saved-file "$NL/saved2.bin" --saved-delay 8 --stop-file "$s3" & local a3=$!
  run_peer pubA alice2 bob "$RESULTS/5c-alice2.json" --expect-saved-files 2 & local n3=$!
  if ! wait $n3; then
    touch "$s3"; wait $a3 || true
    show alice "$RESULTS/5c-alice.json"; show alice2 "$RESULTS/5c-alice2.json"
    fail "второе устройство не скачало файл Избранного, положенный при нём"
  fi
  touch "$s3"
  wait $a3 || { show alice "$RESULTS/5c-alice.json"; fail "первое устройство не завершило отдачу файла Избранного"; }
  python3 - "$RESULTS/5c-alice2.json" "$NL/saved2.bin" <<'PY'
import hashlib, json, sys
r = json.load(open(sys.argv[1]))
sha = lambda p: hashlib.sha256(open(p, "rb").read()).hexdigest()
assert r["saved_files"] >= 2 and r["saved_export"], r
assert sha(r["saved_export"]) == sha(sys.argv[2]), "файл Избранного не совпал с исходным"
print(f"Избранное при обоих устройствах в сети: файл 2 МБ скачан сам, через {r['saved_seconds']:.1f} с от запуска")
PY
}

scenario_cone() {
  nat_mode cone
  log "Сценарий 2: оба за конусным NAT — через STUN"
  register lanA carol; register lanB dave
  run_peer lanB dave carol "$RESULTS/2-dave.json" --expect-messages 10 --expect-file & local b=$!
  run_peer lanA carol dave "$RESULTS/2-carol.json" --send-messages 10 --send-file "$NL/mid.bin" & local a=$!
  wait_pair $a $b carol "$RESULTS/2-carol.json" dave "$RESULTS/2-dave.json"
  check_file dave "$NL/mid.bin"
  local p; p=$(pair_of "$RESULTS/2-dave.json"); echo "пара: $p"
  [[ -n "$p" && "$p" != *relay* ]] || fail "ожидалось соединение через NAT без TURN, получено $p"
}

scenario_symmetric_kill() {
  nat_mode symmetric
  log "Сценарий 3: симметричный NAT — TURN, 1 ГБ, аварийное завершение получателя посередине"
  register lanA erin; register lanB frank
  sample_server "$RESULTS/3-server.json"
  udp_drops "$RESULTS/3-udp-before.txt"
  run_peer lanB frank erin "$RESULTS/3-frank-1.json" --expect-file & local b=$!
  run_peer lanA erin frank "$RESULTS/3-erin.json" --send-file "$NL/big.bin" & local a=$!
  wait_part frank $((400 * 1024 * 1024)) 600 || { show erin "$RESULTS/3-erin.json"; show frank "$RESULTS/3-frank-1.json"; fail "передача не дошла до 400 МБ"; }
  kill -9 $b || true
  wait $b 2>/dev/null || true
  log "получатель аварийно завершён на $(( $(part_size frank) / 1024 / 1024 )) МБ, перезапуск через 3 с"
  sleep 3
  run_peer lanB frank erin "$RESULTS/3-frank-2.json" --expect-file & b=$!
  wait_pair $a $b erin "$RESULTS/3-erin.json" frank "$RESULTS/3-frank-2.json"
  stop_sampling
  udp_drops "$RESULTS/3-udp-after.txt"
  check_file frank "$NL/big.bin"
  local p; p=$(pair_of "$RESULTS/3-frank-2.json"); echo "пара: $p"
  [[ "$p" == *relay* ]] || fail "ожидалось соединение через TURN (relay), получено $p"
  python3 - "$RESULTS/3-frank-2.json" <<'PY'
import json, sys
f = json.load(open(sys.argv[1]))["file"]
assert f["verified"] and f["resumed_from_chunk"] > 0, f
print(f"продолжено с куска {f['resumed_from_chunk']}, в этот раз получено {f['bytes_this_run'] / 1048576:.0f} МБ")
PY
}

scenario_flap() {
  log "Сценарий 4: симметричный NAT, у получателя на 12 секунд пропадает сеть"
  register lanA gina; register lanB hank
  udp_drops "$RESULTS/4-udp-before.txt"
  run_peer lanB hank gina "$RESULTS/4-hank.json" --expect-file & local b=$!
  run_peer lanA gina hank "$RESULTS/4-gina.json" --send-file "$NL/flap.bin" & local a=$!
  wait_part hank $((100 * 1024 * 1024)) 600 || { show gina "$RESULTS/4-gina.json"; show hank "$RESULTS/4-hank.json"; fail "передача не дошла до 100 МБ"; }
  ip -n natB link set wan0 down
  log "сеть получателя выключена на $(( $(part_size hank) / 1024 / 1024 )) МБ"
  sleep 12
  ip -n natB link set wan0 up
  log "сеть получателя включена"
  wait_pair $a $b gina "$RESULTS/4-gina.json" hank "$RESULTS/4-hank.json"
  udp_drops "$RESULTS/4-udp-after.txt"
  check_file hank "$NL/flap.bin"
  python3 - "$RESULTS/4-hank.json" <<'PY'
import json, sys
r = json.load(open(sys.argv[1]))
assert len(r["connections"]) >= 2, "ожидалось новое соединение после обрыва"
print(f"соединений: {len(r['connections'])}, продолжено с куска {r['file']['resumed_from_chunk']}")
PY
}

wait_all() { # имя:отчёт:pid …
  local rc=0 x
  for x in "$@"; do wait "${x##*:}" || rc=1; done
  if [ $rc -ne 0 ]; then
    for x in "$@"; do local r=${x#*:}; show "${x%%:*}" "${r%:*}"; done
    fail "сценарий не прошёл"
  fi
}

call_check() { # отчёт, итог, мин. секунд разговора, мин. пакетов звука получено, [relay|direct], [причина]
  python3 - "$@" <<'PY'
import json, sys
f, result, secs, pk = sys.argv[1], sys.argv[2], int(sys.argv[3]), int(sys.argv[4])
path = sys.argv[5] if len(sys.argv) > 5 else ""
reason = sys.argv[6] if len(sys.argv) > 6 else ""
r = json.load(open(f))
c = r["calls"][-1]
ok = c["result"] == result and c["seconds"] >= secs and c["audio"]["rx_packets"] >= pk
if path == "relay": ok = ok and c["relay"]
if path == "direct": ok = ok and not c["relay"]
if reason: ok = ok and c["reason"] == reason
print(f"{f.split('/')[-1]}: {c['result']} ({c['reason']}), {c['seconds']} с, установлен за {c['setup_ms']} мс, "
      f"через сервер: {c['relay']}, соединений {c['connections']}, звук: отправлено {c['audio']['tx_packets']}, "
      f"получено {c['audio']['rx_packets']} пакетов")
sys.exit(0 if ok else 1)
PY
}

scenario_calls() {
  nat_mode symmetric
  log "Сценарий 6а: bob звонит alice — звонят оба её устройства, отвечает первое, второе перестаёт звонить"
  run_peer pubA alice bob "$RESULTS/6a-alice.json" --answer-calls --expect-calls 1 --expect-call-result answered & local a=$!
  run_peer pubA alice2 bob "$RESULTS/6a-alice2.json" --expect-calls 1 --expect-call-result elsewhere & local a2=$!
  sleep 4
  run_peer pubB bob alice "$RESULTS/6a-bob.json" --call 8 & local b=$!
  wait_all "bob:$RESULTS/6a-bob.json:$b" "alice:$RESULTS/6a-alice.json:$a" "alice2:$RESULTS/6a-alice2.json:$a2"
  call_check "$RESULTS/6a-bob.json" answered 7 300 direct hangup || fail "6а: у вызывающего не тот итог или нет звука"
  call_check "$RESULTS/6a-alice.json" answered 7 300 direct || fail "6а: у ответившего не тот итог или нет звука"
  python3 -c "import json,sys; c=json.load(open(sys.argv[1]))['calls'][-1]; print('второе устройство:', c['result']); sys.exit(0 if c['result']=='elsewhere' else 1)" \
    "$RESULTS/6a-alice2.json" || fail "6а: второе устройство не узнало, что ответили на другом"

  log "Сценарий 6б: звонок через TURN (оба за симметричным NAT)"
  run_peer lanB hank gina "$RESULTS/6b-hank.json" --answer-calls --expect-calls 1 --expect-call-result answered & b=$!
  sleep 2
  run_peer lanA gina hank "$RESULTS/6b-gina.json" --call 8 & a=$!
  wait_all "gina:$RESULTS/6b-gina.json:$a" "hank:$RESULTS/6b-hank.json:$b"
  call_check "$RESULTS/6b-gina.json" answered 7 300 relay hangup || fail "6б: звонок через TURN не прошёл"
  call_check "$RESULTS/6b-hank.json" answered 7 300 relay || fail "6б: у ответившего нет звука через TURN"

  log "Сценарий 6в: у собеседника на 5 секунд пропадает сеть посреди разговора"
  run_peer lanB frank erin "$RESULTS/6c-frank.json" --answer-calls --expect-calls 1 & b=$!
  sleep 2
  run_peer lanA erin frank "$RESULTS/6c-erin.json" --call 30 & a=$!
  sleep 14
  ip -n natB link set wan0 down
  log "сеть frank выключена"
  sleep 5
  ip -n natB link set wan0 up
  log "сеть frank включена"
  wait_all "erin:$RESULTS/6c-erin.json:$a" "frank:$RESULTS/6c-frank.json:$b"
  call_check "$RESULTS/6c-erin.json" answered 28 600 "" hangup || fail "6в: звонок не пережил пропадание сети"

  log "Сценарий 6г: отказ"
  nat_mode cone
  run_peer lanB dave carol "$RESULTS/6d-dave.json" --decline-calls --expect-calls 1 --expect-call-result declined & b=$!
  sleep 2
  run_peer lanA carol dave "$RESULTS/6d-carol.json" --call 5 --expect-call-result declined & a=$!
  wait_all "carol:$RESULTS/6d-carol.json:$a" "dave:$RESULTS/6d-dave.json:$b"
  call_check "$RESULTS/6d-carol.json" declined 0 0 || fail "6г: вызывающий не узнал об отказе"
}

summary() {
  python3 - "$RESULTS" <<'PY' | tee "$RESULTS/summary.md"
import json, os, sys
d = sys.argv[1]
def load(n):
    p = os.path.join(d, n)
    return json.load(open(p)) if os.path.exists(p) else None
rows = [("1. Прямое соединение", "1-bob.json"), ("2. Конусный NAT (STUN)", "2-dave.json"),
        ("3. Симметричный NAT (TURN), получатель упал и продолжил", "3-frank-2.json"),
        ("4. Симметричный NAT, сеть пропала на 12 с", "4-hank.json")]
print("| Сценарий | Пара кандидатов | Соединений | Файл | Скорость | Продолжено с куска | SHA-256 |")
print("|---|---|---|---|---|---|---|")
for name, f in rows:
    r = load(f)
    if not r:
        continue
    c = r["connections"]
    fi = r.get("file") or {}
    pair = f"{c[-1]['local']}↔{c[-1]['remote']}" if c else "—"
    size = f"{fi.get('size', 0) / 1048576:.0f} МБ" if fi else "—"
    speed = f"{fi.get('mbit_s', 0):.0f} Мбит/с" if fi else "—"
    print(f"| {name} | {pair} | {len(c)} | {size} | {speed} | {fi.get('resumed_from_chunk', 0)} | {'совпал' if fi.get('verified') else '—'} |")
for sc in ("3", "4"):
    b, a = os.path.join(d, f"{sc}-udp-before.txt"), os.path.join(d, f"{sc}-udp-after.txt")
    if os.path.exists(b) and os.path.exists(a):
        before = {l.split()[0]: list(map(int, l.split()[1:])) for l in open(b)}
        after = {l.split()[0]: list(map(int, l.split()[1:])) for l in open(a)}
        parts = [f"{ns}: ошибок {after[ns][0]-before[ns][0]}, переполнений очереди {after[ns][1]-before[ns][1]}" for ns in after]
        print(f"\nUDP в сценарии {sc} — " + "; ".join(parts) + ".")
l = load("5-alice2-link.json")
if l:
    print(f"\nСценарий 5 — второе устройство: привязка за {l['link_seconds']:.1f} с, контакты из состояния аккаунта: "
          f"{'да' if l['contacts_synced'] else 'нет'}, история от первого устройства: {l['history']} сообщений "
          f"за {l['history_seconds']:.1f} с, заметок Избранного: {l.get('notes', 0)}"
          f"{' (с правкой)' if l.get('notes_edited') else ''}.")
calls = [("6а. Звонок напрямую, у собеседника два устройства", "6a-bob.json"), ("6б. Звонок через TURN", "6b-gina.json"),
         ("6в. Звонок, у собеседника на 5 с пропала сеть", "6c-erin.json"), ("6г. Отказ", "6d-carol.json")]
if any(load(f) for _, f in calls):
    print("\n| Звонок | Итог | Разговор | Установлен за | Через TURN | Соединений | Пакетов звука получено |")
    print("|---|---|---|---|---|---|---|")
    for name, f in calls:
        r = load(f)
        if not r or not r.get("calls"):
            continue
        c = r["calls"][-1]
        print(f"| {name} | {c['result']} | {c['seconds']} с | {c['setup_ms'] or '—'} мс | {'да' if c['relay'] else 'нет'} | "
              f"{c['connections']} | {c['audio']['rx_packets']} |")
s = load("3-server.json")
if s:
    print(f"\nСервер во время сценария 3 (TURN, 35 % ядра, 512 МБ): процессор в среднем {s['cpu_avg']} %, "
          f"максимум {s['cpu_max']} %, память до {s['rss_max_mb']} МБ, {s['seconds']} с, "
          f"потеряно пакетов в очередях UDP-сокетов сервера: {s.get('udp_queue_drops', '?')}.")
PY
}

case "${1:-all}" in
  all)
    setup_net
    start_server
    head -c $((1024 * 1024 * 1024)) /dev/urandom > "$NL/big.bin"
    head -c $((100 * 1024 * 1024)) /dev/urandom > "$NL/mid.bin"
    head -c $((300 * 1024 * 1024)) /dev/urandom > "$NL/flap.bin"
    scenario_direct
    scenario_devices
    scenario_cone
    scenario_symmetric_kill
    scenario_flap
    scenario_calls
    summary
    ;;
  summary) summary ;;
  *) fail "неизвестный режим $1" ;;
esac
