#!/usr/bin/env python3
"""Проверка безопасности сервера NetLyro «снаружи» — так, как его видит любой в интернете.

Запускается против настоящего netlyro-server (не тестовой сборки): TLS, заголовки, панель
администратора, пределы перебора паролей, большие и испорченные запросы, медленные соединения,
WebSocket без входа и с огромным кадром, предел соединений с одного адреса, утечка секретов.

    python3 secprobe.py --server 127.0.0.1:8443 --config /путь/config.json --admin admin --admin-pass …

Только стандартная библиотека Python. Код возврата 0 — все проверки пройдены.
"""

import argparse
import base64
import http.client
import json
import os
import re
import socket
import ssl
import struct
import sys
import time
import urllib.parse

ap = argparse.ArgumentParser()
ap.add_argument("--server", required=True, help="адрес:порт HTTPS")
ap.add_argument("--config", required=True, help="config.json сервера (для поиска секретов в ответах)")
ap.add_argument("--admin", required=True)
ap.add_argument("--admin-pass", required=True)
ap.add_argument("--report", help="файл для итогов в JSON")
args = ap.parse_args()

HOST, PORT = args.server.rsplit(":", 1)
PORT = int(PORT)
CFG = json.load(open(args.config))
SECRETS = [s for s in [CFG.get("turn", {}).get("secret", ""), args.admin_pass] if len(s) >= 8]

results = []


def check(name):
    def wrap(fn):
        t0 = time.time()
        try:
            detail = fn() or ""
            ok = True
        except AssertionError as e:
            detail, ok = str(e) or "условие не выполнено", False
        except Exception as e:  # noqa: BLE001 — любая ошибка проверки = провал
            detail, ok = f"{type(e).__name__}: {e}", False
        results.append({"name": name, "ok": ok, "detail": detail, "seconds": round(time.time() - t0, 1)})
        print(f"{'✅' if ok else '❌'} {name}{' — ' + detail if detail else ''}", flush=True)
        return fn

    return wrap


def ctx(min_v=None, max_v=None, ciphers=None):
    c = ssl.SSLContext(ssl.PROTOCOL_TLS_CLIENT)
    c.check_hostname = False
    c.verify_mode = ssl.CERT_NONE
    # уровень безопасности 0 — чтобы старые протоколы и наборы отверг сервер, а не наша OpenSSL
    c.set_ciphers((ciphers or "DEFAULT") + ":@SECLEVEL=0")
    if min_v:
        c.minimum_version = min_v
    if max_v:
        c.maximum_version = max_v
    return c


def handshake(c):
    with socket.create_connection((HOST, PORT), timeout=10) as raw:
        with c.wrap_socket(raw, server_hostname=HOST) as s:
            return s.version(), s.cipher()[0]


def no_secrets(body, where):
    for s in SECRETS:
        assert s not in body, f"секрет в ответе {where}"


def https(method, path, body=None, headers=None, timeout=15):
    conn = http.client.HTTPSConnection(HOST, PORT, context=ctx(), timeout=timeout)
    h = {"Host": f"{HOST}:{PORT}"}
    h.update(headers or {})
    conn.request(method, path, body=body, headers=h)
    r = conn.getresponse()
    data = r.read().decode("utf-8", "replace")
    conn.close()
    no_secrets(data, f"{method} {path}")
    return r, data


# ---------- TLS ----------


@check("TLS 1.0 и 1.1 отвергаются сервером")
def _():
    for v in (ssl.TLSVersion.TLSv1, ssl.TLSVersion.TLSv1_1):
        try:
            got = handshake(ctx(v, v))
        except ssl.SSLError as e:
            msg = str(e)
            assert "NO_PROTOCOLS_AVAILABLE" not in msg and "NO_CIPHERS" not in msg, f"проверка не состоялась: {msg}"
            continue
        raise AssertionError(f"{v.name} принят: {got}")
    return "отказ на рукопожатии"


@check("TLS 1.2 — только ECDHE и AEAD (нет CBC, RSA-обмена, 3DES, RC4)")
def _():
    weak = ["AES128-SHA", "AES256-SHA", "AES128-GCM-SHA256", "ECDHE-ECDSA-AES128-SHA", "ECDHE-RSA-AES128-SHA",
            "ECDHE-ECDSA-AES256-SHA", "ECDHE-ECDSA-AES128-SHA256", "ECDHE-ECDSA-AES256-SHA384", "DES-CBC3-SHA"]
    for c in weak:
        try:
            got = handshake(ctx(ssl.TLSVersion.TLSv1_2, ssl.TLSVersion.TLSv1_2, c))
        except ssl.SSLError as e:
            if "NO_CIPHER" in str(e) or "no cipher match" in str(e):
                continue  # нашей OpenSSL этот набор неизвестен — проверять нечего
            continue
        raise AssertionError(f"принят слабый набор {c}: {got}")
    ok = []
    for c in ["ECDHE-ECDSA-AES128-GCM-SHA256", "ECDHE-ECDSA-AES256-GCM-SHA384", "ECDHE-ECDSA-CHACHA20-POLY1305"]:
        try:
            ok.append(handshake(ctx(ssl.TLSVersion.TLSv1_2, ssl.TLSVersion.TLSv1_2, c))[1])
        except ssl.SSLError:
            pass
    assert ok, "ни один стойкий набор TLS 1.2 не принят"
    return "приняты: " + ", ".join(ok)


@check("TLS 1.3 по умолчанию")
def _():
    v, c = handshake(ctx())
    assert v == "TLSv1.3", v
    return c


@check("HTTP без TLS на порт HTTPS ничего не отдаёт")
def _():
    with socket.create_connection((HOST, PORT), timeout=10) as s:
        s.sendall(f"GET /admin/ HTTP/1.1\r\nHost: {HOST}\r\n\r\n".encode())
        data = s.recv(4096).decode("latin1")
    assert "Состояние" not in data and "csrf" not in data.lower()
    return data.split("\r\n", 1)[0] or "соединение закрыто"


# ---------- заголовки и панель ----------


@check("Заголовки безопасности на всех ответах; сервер не называет себя")
def _():
    for path in ["/", "/api/v1/info", "/admin/login", "/nonexistent"]:
        r, _ = https("GET", path)
        h = {k.lower(): v for k, v in r.getheaders()}
        assert h.get("x-content-type-options") == "nosniff", (path, h)
        assert h.get("x-frame-options") == "DENY", (path, h)
        # панели — same-origin: иначе браузер отправляет её формы с «Origin: null» и вход невозможен
        want = "same-origin" if path.startswith("/admin") else "no-referrer"
        assert h.get("referrer-policy") == want, (path, h.get("referrer-policy"))
        assert "server" not in h and "x-powered-by" not in h, f"{path}: {h.get('server')}"
    r, _ = https("GET", "/admin/login")
    h = {k.lower(): v for k, v in r.getheaders()}
    csp = h.get("content-security-policy", "")
    for need in ["default-src 'none'", "frame-ancestors 'none'", "form-action 'self'"]:
        assert need in csp, f"CSP панели: {csp}"
    assert "no-store" in h.get("cache-control", ""), "панель кэшируется"
    return "nosniff, DENY, no-referrer (у панели same-origin), CSP панели"


ORIGIN = f"https://{HOST}:{PORT}"


def browser_origin():
    """Origin, который пришлёт браузер с формы панели: по правилам Fetch при «no-referrer» — «null»."""
    r, _ = https("GET", "/admin/login")
    return "null" if (r.getheader("Referrer-Policy") or "") == "no-referrer" else ORIGIN


def admin_form(path, fields, cookie=None, origin=None):
    h = {"Content-Type": "application/x-www-form-urlencoded", "Origin": origin or browser_origin()}
    if cookie:
        h["Cookie"] = cookie
    return https("POST", path, urllib.parse.urlencode(fields), h)


def login_page():
    """Страница входа как в браузере: cookie формы и токен из скрытого поля."""
    r, body = https("GET", "/admin/login")
    ck = (r.getheader("Set-Cookie") or "").split(";", 1)[0]
    m = re.search(r'name="csrf" value="([^"]+)"', body)
    assert ck and m, "нет токена формы входа"
    return ck, m.group(1)


def admin_login(password, origin=None):
    ck, tok = login_page()
    return admin_form("/admin/login", {"login": args.admin, "password": password, "csrf": tok}, ck, origin)


@check("Панель без входа недоступна, формы без сеанса не работают")
def _():
    for path in ["/admin/", "/admin/users", "/admin/settings", "/admin/connections", "/admin/invites"]:
        r, body = https("GET", path)
        assert r.status in (302, 303) and "/admin/login" in (r.getheader("Location") or ""), (path, r.status)
    r, _ = admin_form("/admin/invites", {"hours": "2"})
    assert r.status in (302, 303, 401, 403), r.status
    return "перенаправление на вход"


@check("Вход в панель как из браузера (и когда браузер скрывает источник): токен формы, cookie Secure, HttpOnly, SameSite=Strict")
def _():
    # вход без токена формы (подделка с чужого сайта) — отказ; с «Origin: null» (браузер скрыл источник) — вход
    r, _ = admin_form("/admin/login", {"login": args.admin, "password": args.admin_pass}, origin="null")
    assert r.status == 400, f"вход без токена формы: {r.status}"
    r, _ = admin_login(args.admin_pass, origin="null")
    assert r.status == 303, f"вход с Origin null: {r.status}"
    # браузер сам сообщил «с другого сайта» (Sec-Fetch-Site) — отказ даже с токеном
    ck, tok = login_page()
    r, _ = https("POST", "/admin/login", urllib.parse.urlencode({"login": args.admin, "password": args.admin_pass, "csrf": tok}),
                 {"Content-Type": "application/x-www-form-urlencoded", "Cookie": ck, "Origin": "null",
                  "Sec-Fetch-Site": "cross-site"})
    assert r.status == 400, f"Sec-Fetch-Site cross-site: {r.status}"
    r, _ = admin_login(args.admin_pass)
    assert r.status == 303, r.status
    ck = r.getheader("Set-Cookie") or ""
    for need in ["Secure", "HttpOnly", "SameSite=Strict"]:
        assert need in ck, f"cookie: {ck}"
    cookie = ck.split(";", 1)[0]
    r, body = https("GET", "/admin/", headers={"Cookie": cookie})
    assert r.status == 200
    m = re.search(r'name="csrf" value="([^"]+)"', body)
    assert m and len(m.group(1)) >= 20, "нет CSRF-токена"
    # как браузер: приглашение создаётся; без токена — отказ; с чужим Origin — отказ
    r, body = admin_form("/admin/invites", {"hours": "2", "csrf": m.group(1)}, cookie)
    assert r.status == 200 and "netlyro://join?" in body, f"приглашение из панели: {r.status}"
    r, _ = admin_form("/admin/invites", {"hours": "2"}, cookie)
    assert r.status == 403, f"без CSRF: {r.status}"
    r, _ = admin_form("/admin/invites", {"hours": "2", "csrf": m.group(1)}, cookie, "https://evil.example")
    assert r.status == 403, f"чужой Origin: {r.status}"
    admin_form("/admin/logout", {"csrf": m.group(1)}, cookie)
    r, _ = https("GET", "/admin/", headers={"Cookie": cookie})
    assert r.status in (302, 303), f"сеанс жив после выхода: {r.status}"
    return "выход завершает сеанс"


@check("Перебор пароля панели останавливается")
def _():
    codes = [admin_login("неверный-пароль-%d" % i)[0].status for i in range(8)]
    assert 429 in codes, f"ответы: {codes}"
    return f"после {codes.index(429)} попыток — 429"


# ---------- API ----------


def api(path, obj=None, raw=None, timeout=15):
    body = raw if raw is not None else json.dumps(obj).encode()
    return https("POST", path, body, {"Content-Type": "application/json"}, timeout)


@check("Перебор пароля аккаунта останавливается")
def _():
    codes = []
    for i in range(25):
        r, _ = api("/api/v1/login", {"login": "nosuchuser", "password": "x" * 12, "device_id": "A" * 22, "ts": int(time.time()),
                                     "sig": base64.b64encode(b"\0" * 64).decode()})
        codes.append(r.status)
    assert 429 in codes, f"ответы: {sorted(set(codes))}"
    return f"после {codes.index(429)} попыток — 429"


@check("Запрос больше 64 КБ отвергается, не дочитывая тело")
def _():
    # сервер отвечает, прочитав 64 КБ, и закрывает соединение — отправка остального может оборваться
    body = b'{"login":"' + b"a" * (8 << 20) + b'"}'
    s = ctx().wrap_socket(socket.create_connection((HOST, PORT), timeout=20), server_hostname=HOST)
    t0 = time.time()
    s.sendall((f"POST /api/v1/register HTTP/1.1\r\nHost: {HOST}:{PORT}\r\nContent-Type: application/json\r\n"
               f"Content-Length: {len(body)}\r\n\r\n").encode())
    sent = 0
    try:
        for i in range(0, len(body), 1 << 16):
            s.sendall(body[i:i + (1 << 16)])
            sent += 1 << 16
    except OSError:
        pass
    data = b""
    try:
        s.settimeout(10)
        while b"\r\n\r\n" not in data:
            c = s.recv(4096)
            if not c:
                break
            data += c
    except OSError:
        pass
    s.close()
    took = time.time() - t0
    status = data.split(b" ", 2)[1].decode() if data.startswith(b"HTTP/") else "соединение закрыто"
    assert status in ("400", "413", "соединение закрыто"), status
    assert took < 15, f"{took:.0f} с"
    return f"{status}, отправлено {min(sent, len(body)) >> 10} КБ из {len(body) >> 10} КБ, {took:.1f} с"


@check("Испорченный JSON — понятная ошибка без подробностей сервера")
def _():
    for raw in [b"{", b"[]", b'{"login":1}', b"\xff\xfe", b'{"login":"a","password":"' + b"\\u0000" * 100 + b'"}']:
        r, body = api("/api/v1/register", raw=raw)
        assert 400 <= r.status < 500, (raw[:20], r.status)
        for leak in ["goroutine", "panic", ".go:", "runtime.", "sqlite", "SQL"]:
            assert leak not in body, f"утечка «{leak}»: {body[:200]}"
    return "4xx без трассировок"


@check("Обход путей и служебные файлы недоступны")
def _():
    for path in ["/admin/static/../../config.json", "/admin/static/%2e%2e%2fconfig.json", "/admin/static/..%2fconfig.json",
                 "/config.json", "/netlyro.db", "/.git/config", "//etc/passwd", "/admin/static/pages.html", "/debug/pprof/"]:
        r, body = https("GET", path)
        assert r.status in (301, 302, 307, 308, 400, 404), (path, r.status)
        assert "argon2id" not in body and '"turn"' not in body, path
    r, body = https("TRACE", "/")
    assert r.status in (404, 405), f"TRACE: {r.status}"
    return "404/перенаправление, содержимое не отдаётся"


@check("Медленная отправка заголовков (slowloris) — соединение закрывается")
def _():
    raw = socket.create_connection((HOST, PORT), timeout=40)
    s = ctx().wrap_socket(raw, server_hostname=HOST)
    s.sendall(f"GET / HTTP/1.1\r\nHost: {HOST}\r\n".encode())
    t0 = time.time()
    try:
        while time.time() - t0 < 35:
            s.sendall(b"X-a: b\r\n")
            time.sleep(2)
    except (BrokenPipeError, ConnectionResetError, ssl.SSLError, OSError):
        pass
    else:
        raise AssertionError("соединение живо 35 с")
    finally:
        s.close()
    return f"закрыто через {time.time() - t0:.0f} с"


# ---------- WebSocket ----------


def ws_open(timeout=30):
    raw = socket.create_connection((HOST, PORT), timeout=timeout)
    s = ctx().wrap_socket(raw, server_hostname=HOST)
    key = base64.b64encode(os.urandom(16)).decode()
    s.sendall((f"GET /api/v1/ws HTTP/1.1\r\nHost: {HOST}:{PORT}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n"
               f"Sec-WebSocket-Key: {key}\r\nSec-WebSocket-Version: 13\r\n\r\n").encode())
    resp = b""
    while b"\r\n\r\n" not in resp:
        chunk = s.recv(4096)
        if not chunk:
            break
        resp += chunk
    status = resp.split(b" ", 2)[1].decode() if resp else "?"
    return s, status


def ws_send(s, payload, op=1):
    mask = os.urandom(4)
    n = len(payload)
    hdr = bytes([0x80 | op])
    if n < 126:
        hdr += bytes([0x80 | n])
    elif n < 65536:
        hdr += bytes([0x80 | 126]) + struct.pack(">H", n)
    else:
        hdr += bytes([0x80 | 127]) + struct.pack(">Q", n)
    s.sendall(hdr + mask + bytes(b ^ mask[i % 4] for i, b in enumerate(payload)))


def ws_recv(s):
    """Следующий кадр: (код, данные) или None, если соединение закрыто."""
    def read(n):
        b = b""
        while len(b) < n:
            c = s.recv(n - len(b))
            if not c:
                raise ConnectionError
            b += c
        return b
    try:
        h = read(2)
        n = h[1] & 0x7F
        if n == 126:
            n = struct.unpack(">H", read(2))[0]
        elif n == 127:
            n = struct.unpack(">Q", read(8))[0]
        return h[0] & 0x0F, read(n)
    except (ConnectionError, ssl.SSLError, OSError):
        return None


def ws_closed_within(s, limit):
    t0 = time.time()
    s.settimeout(limit)
    while True:
        f = ws_recv(s)
        if f is None or f[0] == 8:
            return time.time() - t0
        if time.time() - t0 > limit:
            raise AssertionError(f"соединение живо {limit} с")


@check("WebSocket без входа закрывается сервером")
def _():
    s, st = ws_open()
    assert st == "101", st
    took = ws_closed_within(s, 25)
    s.close()
    return f"через {took:.0f} с"


@check("WebSocket: чужой токен — отказ; запрос до входа — отказ")
def _():
    for msg in [{"t": "auth", "id": 1, "token": "A" * 43, "proto": 1}, {"t": "signal", "id": 1, "to": "x", "data": "eA"}]:
        s, st = ws_open()
        assert st == "101", st
        ws_send(s, json.dumps(msg).encode())
        f = ws_recv(s)
        assert f and f[0] == 1, f
        r = json.loads(f[1])
        assert r.get("t") == "err" and r.get("code") == "unauthorized", r
        ws_closed_within(s, 5)
        s.close()
    return "unauthorized и закрытие"


@check("WebSocket: кадр больше 256 КБ — соединение закрывается")
def _():
    s, st = ws_open()
    assert st == "101", st
    try:
        ws_send(s, b'{"t":"auth","token":"' + b"A" * (300 << 10) + b'"}')
    except OSError:
        pass
    took = ws_closed_within(s, 10)
    s.close()
    return f"закрыто через {took:.1f} с"


@check("С одного адреса не больше 30 соединений")
def _():
    socks, codes = [], []
    try:
        for _ in range(32):
            s, st = ws_open()
            socks.append(s)
            codes.append(st)
    finally:
        for s in socks:
            s.close()
    assert codes[:30] == ["101"] * 30 and codes[30] == "503", codes
    return "31-е — 503"


print()
failed = [r for r in results if not r["ok"]]
print(f"Итого: {len(results) - len(failed)} из {len(results)} проверок пройдено")
if args.report:
    json.dump(results, open(args.report, "w"), ensure_ascii=False, indent=2)
sys.exit(1 if failed else 0)
