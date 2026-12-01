# Протокол клиент — сервер NetLyro (версия 1)

Сервер только координирует: всё содержимое общения идёт напрямую между устройствами
([архитектура](ARCHITECTURE.md)). Здесь описан обмен клиента с сервером-координатором.

- Транспорт: HTTPS (TLS 1.3, минимум 1.2), один порт. Самоподписанный сертификат клиент проверяет по отпечатку
  `fp` из ссылки (SHA-256 открытого ключа сертификата, base64url).
- Все строки — UTF-8, двоичные данные — base64 (стандартный или url, с дополнением или без).
- Ошибка HTTP: `{"error": "<код>", "message": "<текст для человека>"}`.

## 1. Ссылки

| Ссылка | Назначение |
|---|---|
| `netlyro://join?s=<сервер>&t=<приглашение>[&fp=<отпечаток>]` | приглашение на регистрацию (QR-код из панели) |
| `netlyro://server?s=<сервер>[&fp=<отпечаток>]` | адрес сервера (открытая регистрация) |
| `netlyro://contact?s=<сервер>&u=<идентификатор>&k=<отпечаток ключа аккаунта>` | добавить контакт (создаёт клиент) |

`<сервер>` — `host` или `host:port` (порт опускается, если 443).

## 2. Ключи и подписанный список устройств

| Ключ | Формат |
|---|---|
| ключ аккаунта | Ed25519, 32 байта |
| `curve` устройства | Curve25519 (ключ личности Olm), 32 байта; нулевой и «слабые» ключи сервер отклоняет |
| `ed` устройства | Ed25519 (ключ подписи Olm), 32 байта |
| `id` устройства | 16–64 символа base64url, создаёт клиент (рекомендуется 16 случайных байт) |

**Подписанный список устройств** — JSON, клиент подписывает его **точные байты** ключом аккаунта, сервер хранит
и отдаёт их без изменений:

```json
{"v":1,"user":"<логин>","version":3,"devices":[{"id":"…","curve":"…","ed":"…"}]}
```

В запросах передаётся `list` (base64 байтов JSON) и `sig` (base64 подписи Ed25519). Правила сервера: подпись
верна; `user` — логин владельца; `version` строго больше текущей; каждое устройство уже зарегистрировано с теми же
ключами (или добавляется прямо сейчас); устройства, которых нет в списке, удаляются. Не больше 10 устройств.
Клиенты собеседников проверяют то же и запоминают наибольшую версию.

## 3. HTTP

### `GET /api/v1/info`
```json
{"name":"NetLyro","version":"0.1.0","proto":1,"registration":"invite","turn":true}
```

### `POST /api/v1/register` — новый аккаунт с первым устройством
```json
{"login":"anna","password":"…","invite":"<токен или пусто>","account_key":"…",
 "device":{"id":"…","name":"Ноутбук","platform":"windows|linux|macos|android","curve":"…","ed":"…"},
 "list":"…","sig":"…"}
```
Список — версия ≥ 1 и только это устройство. Ответ: `{"token":"…","device_id":"…","user":{"id":"K7Q39FX2","login":"anna"}}`.
Ошибки: `invite_required`, `invite_invalid`, `login_taken`, `limit`, `bad_request`, `rate_limited`.
Логин: 3–32 символа `a-z 0-9 _ . -`, начинается с буквы; пароль — от 8 символов.

### `POST /api/v1/invite/check` — `{"token":"…"}` → `{"valid":true}`

### `POST /api/v1/login` — повторный вход подтверждённого устройства
```json
{"login":"anna","password":"…","device_id":"…","ts":1764600000,"sig":"…"}
```
`sig` — подпись ключом `ed` устройства строки `netlyro-login-v1\n<логин>\n<device_id>\n<ts>`; `ts` — Unix-время,
расхождение с сервером не больше 5 минут; одна подпись принимается один раз.
Ответ: `{"token","device_id","must_change_password","user"}`. Ошибки: `bad_credentials`, `blocked`,
`recover_required` (аккаунт сброшен администратором), `unknown_device`, `bad_signature`, `replay`, `clock`, `rate_limited`
(5 неудачных паролей подряд — блокировка логина на 15 минут).

### `POST /api/v1/link/start` — новое устройство просит доступ
`{"login","password","device":{…}}` → `{"link_id","secret","expires_in":600,"trusted_online":1}`.
Доверенные устройства получают событие `link.request`. Дальше новое устройство открывает WebSocket и входит
сообщением `link.auth` (раздел 4).

### `POST /api/v1/recover` — первое устройство после сброса аккаунта
Тело как у регистрации, без `invite`, с новым `account_key`. Разрешено только после сброса администратором.
Ответ как у входа, `must_change_password: true`.

## 4. WebSocket `GET /api/v1/ws`

Текстовые кадры JSON. Запрос: `{"t":"<тип>","id":<любое значение>, …}`. Ответ с тем же `id`:
`{"t":"ok","id":…, …}` или `{"t":"err","id":…,"code":"…","msg":"…"}`. Сервер присылает WebSocket ping раз в
4 минуты (настраивается); соединение без активности дольше 2 × ping + 1 минута закрывается.

**Первое сообщение** (в течение 15 секунд):
- `{"t":"auth","token":"…","proto":1}` → `{"user":{"id","login"},"device_id","must_change_password","proto","server_time","otk_count"}`.
  Затем сервер присылает действующие `link.request`.
- `{"t":"link.auth","link_id":"…","secret":"…"}` — новое устройство; доступен только `link.relay`.

| Запрос | Поля | Ответ |
|---|---|---|
| `ping` | — | — |
| `keys.upload` | `otks:[{id,key}]` (≤ 50), `fallback:{id,key}` | `count` — сколько одноразовых ключей у устройства |
| `keys.count` | — | `count` |
| `keys.claim` | `devices:[id]` (≤ 10) | `keys:{device_id:{id,key,fallback}}` — одноразовый ключ удаляется, резервный остаётся |
| `user.get` | `user` (идентификатор) или `login` | `user:{id,login,account_key,list,sig,list_version,devices:[{id,name,platform}],online:[id]}` |
| `presence.sub` | `users:[id]` (≤ 100, заменяет прежнюю подписку) | `online:{id:[device_id]}` |
| `signal` | `to` (device_id), `data` (≤ 96 КБ base64, зашифровано Olm) | — или `offline` |
| `turn.creds` | — | `ice_servers:[{urls},{urls,username,credential}]`, `ttl` |
| `devices.list` | — | `devices:[{id,name,platform,curve,ed,created_at,last_seen,online,current}]`, `list`, `sig`, `list_version` |
| `devices.set_list` | `list`, `sig` | `removed:[id]`, `list_version` — отзыв устройств |
| `account.rotate` | `account_key`, `list`, `sig` (тот же набор устройств, подпись новым ключом) | `list_version` |
| `state.get` | — | `version`, `blob` |
| `state.put` | `base_version`, `blob` (≤ 64 КБ, зашифровано) | `version`; при конфликте ошибка `conflict` с текущей `version` |
| `sessions.end_others` | — | — |
| `password.change` | `old`, `new` | — |
| `link.relay` | доверенное: `link_id`, `data`; новое: `data` (≤ 32 КБ) | — |
| `link.approve` | `link_id`, `list`, `sig` (новый список с добавляемым устройством) | `list_version` |
| `link.reject` | `link_id` | — |

Пока у пользователя временный пароль, доступны только `password.change` и `ping` (ошибка `password_change_required`).

**События сервера:**

| Событие | Поля |
|---|---|
| `presence` | `user`, `devices:[id]` — подключённые устройства (пустой список — не в сети) |
| `signal` | `from` (идентификатор), `from_device`, `data` |
| `devices.changed` | `user` — изменился список устройств или ключ аккаунта: перечитать `user.get`, проверить подпись |
| `state.changed` | `version` — другое своё устройство обновило состояние |
| `link.request` | `link_id`, `device:{id,name,platform,curve,ed}`, `expires_in` |
| `link.relay` | доверенному: `link_id`, `data`; новому: `data` |
| `link.approved` | новому устройству: `token`, `device_id`, `user` |
| `link.rejected` | новому устройству |
| `link.cancelled` | `link_id` — запрос обработан другим устройством, отменён или истёк |
| `closed` | `reason`: `revoked`, `replaced`, `session_ended`, `blocked`, `deleted`, `reset`, `restart`, `link_done`, `link_rejected`, `link_expired` |

**Коды ошибок:** `bad_request`, `unauthorized`, `forbidden`, `not_found`, `offline`, `rate_limited`, `conflict`,
`limit`, `password_change_required`, `unsupported_protocol`, `internal`.

## 5. Пределы

| Что | Предел |
|---|---|
| Сообщение WebSocket | 256 КБ |
| Запросов от одного соединения | 30/с (всплеск 60) |
| Сигнализации от одного соединения | 50/с (всплеск 100) |
| Соединений всего / с одного IP | 500 / 30 |
| Регистраций с одного IP | 10 в час (всплеск 5) |
| Входов, запросов устройств, восстановлений с одного IP | 20 в минуту |
| Неудачных паролей на логин | 5 за 15 минут → блокировка на 15 минут |
| Запросов на добавление устройства | 3 на пользователя, 20 всего, живут 10 минут |
| Устройств на аккаунт | 10 |
| Одноразовых ключей на устройство | 50 |
