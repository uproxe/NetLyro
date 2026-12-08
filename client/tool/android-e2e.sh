#!/usr/bin/env bash
# Сквозная проверка на эмуляторе Android: приложение (движок, libwebrtc) ↔ тестовый клиент на машине
# сборки через настоящий сервер. Запускается из android-emulator-runner (каталог client).
# Нужны: NL (каталог с сервером, тестовым клиентом и файлом), IP, FP, SHA.
set -euo pipefail
adb wait-for-device
adb shell getprop ro.build.version.release
adb shell getprop ro.product.cpu.abi

# Тестовый клиент ждёт, пока приложение зарегистрируется: о готовности приложение пишет в журнал flutter test.
: > "$NL/flutter.log"
(
  for _ in $(seq 1 1200); do
    grep -q 'NETLYRO-STEP связь есть, bob готов' "$NL/flutter.log" && break
    sleep 1
  done
  exec "$NL/netlyro-peer" run --server "$IP:8443" --fp "$FP" --data "$NL/alice" --password 'пароль-испытания' \
    --peer bob --send-messages 2 --tag 'от alice' --expect-messages 3 --expect-files-in 1 --send-file "$NL/file.bin" \
    --download "$NL/alice-dl" --timeout 600 --report "$NL/alice.json" > "$NL/alice.out" 2> "$NL/alice.log"
) &
PEER=$!

set +e
flutter test integration_test/p2p_test.dart -d emulator-5554 --reporter expanded \
  --dart-define=SERVER="$IP:8443" --dart-define=FP="$FP" --dart-define=READY=bob.ready \
  --dart-define=EXPECT_SHA="$SHA" --dart-define=RESULT=app.json --dart-define=STEPS=steps.log \
  --dart-define=CALL=false > "$NL/flutter.log" 2>&1
APP=$?
set -e
echo "----- ход испытания в приложении"
grep -o 'NETLYRO-STEP .*' "$NL/flutter.log" | sed 's/^NETLYRO-STEP //' || true
sed -n 's/.*NETLYRO-RESULT //p' "$NL/flutter.log" | tail -1 > "$NL/app.json"
if [ $APP -ne 0 ] || [ ! -s "$NL/app.json" ]; then
  echo "----- flutter test (конец)"; tail -150 "$NL/flutter.log"
  echo "----- logcat (конец)"; adb logcat -d -t 300 2>/dev/null | grep -v "^--------- " | tail -150 || true
  kill $PEER 2>/dev/null || true
  exit 1
fi
wait $PEER
echo "----- приложение"; cat "$NL/app.json"
echo "----- тестовый клиент"; cat "$NL/alice.json"
