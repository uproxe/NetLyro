//! Связь с сервером-координатором: HTTPS для регистрации и входа, WebSocket для всего остального.
//!
//! - Сертификат сервера проверяется либо по корневым сертификатам (Let's Encrypt и др.), либо — для
//!   самоподписанного — по отпечатку открытого ключа `fp` из ссылки-приглашения (SHA-256 SPKI, base64url).
//! - Собственный небольшой HTTP-клиент: запросов всего несколько, тянуть большую библиотеку незачем.
//! - WebSocket: запросы с идентификатором и ответом, события сервера — в отдельный канал.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::CryptoProvider;
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{ClientConfig, DigitallySignedStruct, SignatureScheme};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::{mpsc, oneshot};
use tokio_rustls::TlsConnector;
use tokio_rustls::client::TlsStream;
use tokio_tungstenite::tungstenite::Message;

use crate::account::{AccountKey, DeviceList};
use crate::device::DeviceIdentity;
use crate::util::{b64url, now_ms};
use crate::{Error, Result};

/// Версия протокола клиент — сервер.
pub const PROTO: u32 = 1;
const HTTP_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_HTTP_RESPONSE: usize = 1024 * 1024;

/// Адрес сервера и способ проверки его сертификата.
#[derive(Clone)]
pub struct Server {
    host: String,
    port: u16,
    name: ServerName<'static>,
    tls: Arc<ClientConfig>,
}

impl std::fmt::Debug for Server {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Server({}:{})", self.host, self.port)
    }
}

/// Данные сеанса после входа.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Session {
    pub token: String,
    pub device_id: String,
    pub user_id: String,
    pub login: String,
    pub must_change_password: bool,
}

/// Описание устройства для регистрации и привязки.
#[derive(Debug, Clone)]
pub struct DeviceInfo {
    pub name: String,
    /// `windows`, `linux`, `macos`, `android`.
    pub platform: String,
}

impl DeviceInfo {
    /// Платформа текущей сборки.
    pub fn this_platform(name: &str) -> Self {
        let platform = if cfg!(target_os = "android") {
            "android"
        } else if cfg!(windows) {
            "windows"
        } else if cfg!(target_os = "macos") {
            "macos"
        } else if cfg!(target_os = "ios") {
            "ios"
        } else {
            "linux"
        };
        Self { name: name.to_owned(), platform: platform.to_owned() }
    }

    fn json(&self, dev: &DeviceIdentity) -> Value {
        json!({"id": dev.id, "name": self.name, "platform": self.platform, "curve": dev.curve_b64(), "ed": dev.ed_b64()})
    }
}

fn provider() -> Arc<CryptoProvider> {
    Arc::new(rustls::crypto::ring::default_provider())
}

impl Server {
    /// `addr` — `host`, `host:port` или `https://host:port`; `fp` — отпечаток из ссылки (для самоподписанного сертификата).
    pub fn new(addr: &str, fp: Option<&str>) -> Result<Self> {
        let a = addr.trim().trim_start_matches("https://").trim_start_matches("netlyro://").trim_end_matches('/');
        let (host, port) = split_host_port(a)?;
        let name = ServerName::try_from(host.clone()).map_err(|_| Error::Invalid(format!("адрес сервера: {host}")))?;
        let provider = provider();
        let builder = ClientConfig::builder_with_provider(provider.clone())
            .with_safe_default_protocol_versions()
            .map_err(|e| Error::Net(e.to_string()))?;
        let mut cfg = match fp.map(str::trim).filter(|s| !s.is_empty()) {
            Some(fp) => {
                let want = crate::util::b64_decode_array::<32>(fp)
                    .map_err(|_| Error::Invalid("отпечаток сертификата сервера".into()))?;
                builder
                    .dangerous()
                    .with_custom_certificate_verifier(Arc::new(PinnedSpki { want, provider }))
                    .with_no_client_auth()
            }
            None => {
                let mut roots = rustls::RootCertStore::empty();
                roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
                builder.with_root_certificates(roots).with_no_client_auth()
            }
        };
        cfg.alpn_protocols = vec![b"http/1.1".to_vec()];
        Ok(Self { host, port, name, tls: Arc::new(cfg) })
    }

    /// `host:port` для журнала и ссылок.
    pub fn addr(&self) -> String {
        if self.host.contains(':') {
            format!("[{}]:{}", self.host, self.port)
        } else {
            format!("{}:{}", self.host, self.port)
        }
    }

    /// Хост (адрес серверов STUN и TURN совпадает с ним).
    pub fn host(&self) -> &str {
        &self.host
    }

    async fn connect(&self) -> Result<TlsStream<TcpStream>> {
        let tcp = tokio::time::timeout(HTTP_TIMEOUT, TcpStream::connect((self.host.as_str(), self.port)))
            .await
            .map_err(|_| Error::Net("сервер не отвечает".into()))?
            .map_err(|e| Error::Net(format!("подключение к серверу: {e}")))?;
        let _ = tcp.set_nodelay(true);
        TlsConnector::from(self.tls.clone())
            .connect(self.name.clone(), tcp)
            .await
            .map_err(|e| Error::Net(format!("TLS: {e}")))
    }

    /// HTTP-запрос; ответ — JSON. Ошибка сервера — [`Error::Api`].
    pub async fn http(&self, method: &str, path: &str, body: Option<&Value>) -> Result<Value> {
        let stream = self.connect().await?;
        let body = body.map(|b| b.to_string()).unwrap_or_default();
        let host = if self.port == 443 { self.host.clone() } else { self.addr() };
        let req = format!(
            "{method} {path} HTTP/1.1\r\nHost: {host}\r\nUser-Agent: NetLyro/{}\r\nAccept: application/json\r\n\
             Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            env!("CARGO_PKG_VERSION"),
            body.len()
        );
        let (status, resp) = tokio::time::timeout(HTTP_TIMEOUT, exchange(stream, req.as_bytes()))
            .await
            .map_err(|_| Error::Net("сервер не ответил вовремя".into()))??;
        let v: Value = if resp.is_empty() { Value::Null } else { serde_json::from_slice(&resp)? };
        if (200..300).contains(&status) {
            Ok(v)
        } else {
            Err(Error::Api {
                code: v["error"].as_str().unwrap_or("http").to_owned(),
                message: v["message"].as_str().map(str::to_owned).unwrap_or_else(|| format!("HTTP {status}")),
            })
        }
    }

    /// Сведения о сервере (`/api/v1/info`).
    pub async fn info(&self) -> Result<Value> {
        self.http("GET", "/api/v1/info", None).await
    }

    /// Регистрация аккаунта с первым устройством: создаёт подписанный список из одного устройства.
    pub async fn register(
        &self,
        login: &str,
        password: &str,
        invite: Option<&str>,
        account: &AccountKey,
        dev: &DeviceIdentity,
        info: &DeviceInfo,
    ) -> Result<Session> {
        let (list, sig) = DeviceList::new(login, 1, vec![dev.listed()]).sign(account).to_wire();
        let body = json!({
            "login": login, "password": password, "invite": invite.unwrap_or(""),
            "account_key": account.public_b64(), "device": info.json(dev), "list": list, "sig": sig,
        });
        session(&self.http("POST", "/api/v1/register", Some(&body)).await?)
    }

    /// Повторный вход: пароль + подпись ключом устройства.
    pub async fn login(&self, login: &str, password: &str, dev: &DeviceIdentity) -> Result<Session> {
        let ts = now_ms() / 1000;
        let body = json!({"login": login, "password": password, "device_id": dev.id, "ts": ts,
                          "sig": dev.login_signature(login, ts)});
        session(&self.http("POST", "/api/v1/login", Some(&body)).await?)
    }

    /// Новое устройство просит доступ к аккаунту: `(link_id, secret)`.
    pub async fn link_start(
        &self,
        login: &str,
        password: &str,
        dev: &DeviceIdentity,
        info: &DeviceInfo,
    ) -> Result<(String, String)> {
        let v = self
            .http(
                "POST",
                "/api/v1/link/start",
                Some(&json!({"login": login, "password": password, "device": info.json(dev)})),
            )
            .await?;
        Ok((str_field(&v, "link_id")?, str_field(&v, "secret")?))
    }

    /// WebSocket с входом по токену. Возвращает соединение, ответ на `auth` и поток событий.
    pub async fn connect_ws(&self, token: &str) -> Result<(Ws, Value, mpsc::Receiver<Value>)> {
        self.open_ws(json!({"t": "auth", "token": token, "proto": PROTO})).await
    }

    /// WebSocket нового устройства в процессе привязки. `seen` — сколько сообщений доверенного устройства
    /// уже получено (при переподключении сервер досылает остальные).
    pub async fn connect_link_ws(
        &self,
        link_id: &str,
        secret: &str,
        seen: u64,
    ) -> Result<(Ws, Value, mpsc::Receiver<Value>)> {
        self.open_ws(json!({"t": "link.auth", "link_id": link_id, "secret": secret, "seen": seen})).await
    }

    async fn open_ws(&self, first: Value) -> Result<(Ws, Value, mpsc::Receiver<Value>)> {
        let stream = self.connect().await?;
        let url = format!("wss://{}/api/v1/ws", self.addr());
        let (mut ws, _) = tokio::time::timeout(HTTP_TIMEOUT, tokio_tungstenite::client_async(url, stream))
            .await
            .map_err(|_| Error::Net("сервер не ответил вовремя".into()))?
            .map_err(|e| Error::Net(format!("WebSocket: {e}")))?;
        let mut first = first;
        first["id"] = json!(0);
        ws.send(Message::text(first.to_string())).await.map_err(|e| Error::Net(e.to_string()))?;
        // Ответ на вход — первое текстовое сообщение.
        let auth = loop {
            let m = tokio::time::timeout(HTTP_TIMEOUT, ws.next())
                .await
                .map_err(|_| Error::Net("нет ответа на вход".into()))?
                .ok_or_else(|| Error::Net("соединение закрыто".into()))?
                .map_err(|e| Error::Net(e.to_string()))?;
            if let Message::Text(t) = m {
                break serde_json::from_str::<Value>(t.as_str())?;
            }
        };
        if auth["t"] == "err" {
            return Err(api_err(&auth));
        }
        let (cmd_tx, cmd_rx) = mpsc::channel::<Cmd>(256);
        let (ev_tx, ev_rx) = mpsc::channel::<Value>(1024);
        tokio::spawn(ws_task(ws, cmd_rx, ev_tx));
        Ok((Ws { tx: cmd_tx }, auth, ev_rx))
    }
}

fn split_host_port(a: &str) -> Result<(String, u16)> {
    if a.is_empty() {
        return Err(Error::Invalid("пустой адрес сервера".into()));
    }
    if let Some(rest) = a.strip_prefix('[') {
        // [IPv6]:port
        let (h, p) = rest.split_once(']').ok_or_else(|| Error::Invalid("адрес сервера".into()))?;
        let port =
            p.strip_prefix(':').map(|p| p.parse::<u16>()).transpose().map_err(|_| Error::Invalid("порт".into()))?;
        return Ok((h.to_owned(), port.unwrap_or(443)));
    }
    match a.rsplit_once(':') {
        Some((h, p)) if !h.contains(':') => Ok((h.to_owned(), p.parse().map_err(|_| Error::Invalid("порт".into()))?)),
        _ => Ok((a.to_owned(), 443)),
    }
}

fn str_field(v: &Value, k: &str) -> Result<String> {
    v[k].as_str().map(str::to_owned).ok_or_else(|| Error::Invalid(format!("нет поля {k} в ответе сервера")))
}

fn session(v: &Value) -> Result<Session> {
    Ok(Session {
        token: str_field(v, "token")?,
        device_id: str_field(v, "device_id")?,
        user_id: v["user"]["id"].as_str().unwrap_or_default().to_owned(),
        login: v["user"]["login"].as_str().unwrap_or_default().to_owned(),
        must_change_password: v["must_change_password"].as_bool().unwrap_or(false),
    })
}

fn api_err(v: &Value) -> Error {
    Error::Api {
        code: v["code"].as_str().unwrap_or("error").to_owned(),
        message: v["msg"].as_str().unwrap_or_default().to_owned(),
    }
}

/// Отправить запрос и прочитать ответ HTTP/1.1 (Content-Length или chunked).
async fn exchange<S: AsyncRead + AsyncWrite + Unpin>(mut s: S, req: &[u8]) -> Result<(u16, Vec<u8>)> {
    s.write_all(req).await.map_err(|e| Error::Net(e.to_string()))?;
    s.flush().await.map_err(|e| Error::Net(e.to_string()))?;
    let mut buf = Vec::with_capacity(4096);
    let mut tmp = [0u8; 8192];
    let head_end = loop {
        if let Some(p) = find(&buf, b"\r\n\r\n") {
            break p;
        }
        let n = s.read(&mut tmp).await.map_err(|e| Error::Net(e.to_string()))?;
        if n == 0 {
            return Err(Error::Net("сервер закрыл соединение".into()));
        }
        buf.extend_from_slice(&tmp[..n]);
        if buf.len() > MAX_HTTP_RESPONSE {
            return Err(Error::Net("слишком большой ответ".into()));
        }
    };
    let head = String::from_utf8_lossy(&buf[..head_end]).into_owned();
    let mut lines = head.split("\r\n");
    let status: u16 = lines
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|c| c.parse().ok())
        .ok_or_else(|| Error::Net("неверный ответ HTTP".into()))?;
    let mut length: Option<usize> = None;
    let mut chunked = false;
    for l in lines {
        if let Some((k, v)) = l.split_once(':') {
            let k = k.trim().to_ascii_lowercase();
            let v = v.trim();
            if k == "content-length" {
                length = v.parse().ok();
            } else if k == "transfer-encoding" && v.to_ascii_lowercase().contains("chunked") {
                chunked = true;
            }
        }
    }
    let mut body = buf[head_end + 4..].to_vec();
    loop {
        if let Some(n) = length
            && !chunked
            && body.len() >= n
        {
            body.truncate(n);
            break;
        }
        if chunked && let Some(done) = dechunk(&body)? {
            body = done;
            break;
        }
        let n = match s.read(&mut tmp).await {
            Ok(n) => n,
            // Без close_notify — считаем, что ответ закончился.
            Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => 0,
            Err(e) => return Err(Error::Net(e.to_string())),
        };
        if n == 0 {
            if chunked || length.is_some_and(|l| body.len() < l) {
                return Err(Error::Net("ответ сервера оборван".into()));
            }
            break;
        }
        body.extend_from_slice(&tmp[..n]);
        if body.len() > MAX_HTTP_RESPONSE {
            return Err(Error::Net("слишком большой ответ".into()));
        }
    }
    Ok((status, body))
}

fn find(hay: &[u8], needle: &[u8]) -> Option<usize> {
    hay.windows(needle.len()).position(|w| w == needle)
}

/// Разбор chunked; `None` — данных ещё не хватает.
fn dechunk(b: &[u8]) -> Result<Option<Vec<u8>>> {
    let mut out = Vec::new();
    let mut i = 0;
    loop {
        let Some(e) = find(&b[i..], b"\r\n") else { return Ok(None) };
        let size_s = std::str::from_utf8(&b[i..i + e]).map_err(|_| Error::Net("chunked".into()))?;
        let size = usize::from_str_radix(size_s.split(';').next().unwrap_or("").trim(), 16)
            .map_err(|_| Error::Net("chunked".into()))?;
        i += e + 2;
        if size == 0 {
            return Ok(Some(out));
        }
        if b.len() < i + size + 2 {
            return Ok(None);
        }
        out.extend_from_slice(&b[i..i + size]);
        i += size + 2;
    }
}

/// Проверка самоподписанного сертификата по отпечатку открытого ключа.
#[derive(Debug)]
struct PinnedSpki {
    want: [u8; 32],
    provider: Arc<CryptoProvider>,
}

impl ServerCertVerifier for PinnedSpki {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp: &[u8],
        _now: UnixTime,
    ) -> std::result::Result<ServerCertVerified, rustls::Error> {
        let spki = spki_of(end_entity.as_ref())
            .ok_or_else(|| rustls::Error::General("не удалось разобрать сертификат".into()))?;
        let mut got = [0u8; 32];
        got.copy_from_slice(&Sha256::digest(spki));
        if got == self.want {
            Ok(ServerCertVerified::assertion())
        } else {
            Err(rustls::Error::General(format!("отпечаток сертификата сервера не совпал: {}", b64url(got))))
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(message, cert, dss, &self.provider.signature_verification_algorithms)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(message, cert, dss, &self.provider.signature_verification_algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider.signature_verification_algorithms.supported_schemes()
    }
}

/// Отпечаток открытого ключа сертификата (SHA-256 SPKI, base64url) — как `fp` у сервера.
pub fn spki_fingerprint(cert_der: &[u8]) -> Option<String> {
    spki_of(cert_der).map(|s| b64url(Sha256::digest(s)))
}

/// Элемент DER: тег, полный элемент, содержимое, остаток.
type DerItem<'a> = (u8, &'a [u8], &'a [u8], &'a [u8]);

fn der(b: &[u8]) -> Option<DerItem<'_>> {
    let tag = *b.first()?;
    let l0 = *b.get(1)? as usize;
    let (len, hdr) = if l0 < 0x80 {
        (l0, 2)
    } else {
        let n = l0 & 0x7f;
        if n == 0 || n > 4 || b.len() < 2 + n {
            return None;
        }
        let mut len = 0usize;
        for x in &b[2..2 + n] {
            len = (len << 8) | *x as usize;
        }
        (len, 2 + n)
    };
    let end = hdr.checked_add(len)?;
    if b.len() < end {
        return None;
    }
    Some((tag, &b[..end], &b[hdr..end], &b[end..]))
}

/// SubjectPublicKeyInfo из сертификата X.509 (DER).
fn spki_of(cert: &[u8]) -> Option<&[u8]> {
    let (t, _, cert_body, _) = der(cert)?;
    if t != 0x30 {
        return None;
    }
    let (t, _, tbs, _) = der(cert_body)?;
    if t != 0x30 {
        return None;
    }
    let mut rest = tbs;
    // [0] version — необязательное поле.
    if rest.first() == Some(&0xa0) {
        rest = der(rest)?.3;
    }
    // serialNumber, signature, issuer, validity, subject
    for _ in 0..5 {
        rest = der(rest)?.3;
    }
    let (t, full, _, _) = der(rest)?;
    (t == 0x30).then_some(full)
}

// ---------- WebSocket ----------

enum Cmd {
    Request(Value, oneshot::Sender<Result<Value>>),
    Close,
}

/// Соединение WebSocket с сервером. Клонируется; при обрыве запросы возвращают [`Error::Net`],
/// а в поток событий приходит `{"t":"disconnected"}`.
#[derive(Clone)]
pub struct Ws {
    tx: mpsc::Sender<Cmd>,
}

impl Ws {
    /// Запрос с ожиданием ответа (до 30 секунд).
    pub async fn request(&self, t: &str, fields: Value) -> Result<Value> {
        let mut m = if fields.is_object() { fields } else { json!({}) };
        m["t"] = json!(t);
        let (tx, rx) = oneshot::channel();
        self.tx.send(Cmd::Request(m, tx)).await.map_err(|_| Error::Net("нет связи с сервером".into()))?;
        tokio::time::timeout(HTTP_TIMEOUT, rx)
            .await
            .map_err(|_| Error::Net("сервер не ответил вовремя".into()))?
            .map_err(|_| Error::Net("нет связи с сервером".into()))?
    }

    /// Закрыть соединение.
    pub async fn close(&self) {
        let _ = self.tx.send(Cmd::Close).await;
    }

    /// Соединение живо.
    pub fn is_open(&self) -> bool {
        !self.tx.is_closed()
    }

    // ----- запросы протокола -----

    pub async fn upload_keys(
        &self,
        otks: &[crate::device::PublicOtk],
        fallback: Option<&crate::device::PublicOtk>,
    ) -> Result<u64> {
        let mut m = json!({"otks": otks});
        if let Some(f) = fallback {
            m["fallback"] = json!(f);
        }
        Ok(self.request("keys.upload", m).await?["count"].as_u64().unwrap_or(0))
    }

    /// Одноразовые ключи устройств: device_id → ключ (одноразовый или резервный).
    pub async fn claim_keys(&self, devices: &[String]) -> Result<HashMap<String, String>> {
        let v = self.request("keys.claim", json!({"devices": devices})).await?;
        let mut out = HashMap::new();
        if let Some(m) = v["keys"].as_object() {
            for (id, k) in m {
                if let Some(key) = k["key"].as_str() {
                    out.insert(id.clone(), key.to_owned());
                }
            }
        }
        Ok(out)
    }

    /// Пользователь по логину.
    pub async fn user_by_login(&self, login: &str) -> Result<Value> {
        Ok(self.request("user.get", json!({"login": login})).await?["user"].clone())
    }

    /// Пользователь по идентификатору.
    pub async fn user_by_id(&self, id: &str) -> Result<Value> {
        Ok(self.request("user.get", json!({"user": id})).await?["user"].clone())
    }

    /// Подписка на онлайн-статус: user_id → подключённые устройства.
    pub async fn presence_sub(&self, users: &[String]) -> Result<Value> {
        Ok(self.request("presence.sub", json!({"users": users})).await?["online"].clone())
    }

    /// Переслать зашифрованную сигнализацию устройству. `Ok(false)` — устройство не в сети.
    pub async fn signal(&self, to_device: &str, data: &str) -> Result<bool> {
        match self.request("signal", json!({"to": to_device, "data": data})).await {
            Ok(_) => Ok(true),
            Err(Error::Api { code, .. }) if code == "offline" => Ok(false),
            Err(e) => Err(e),
        }
    }

    /// Серверы ICE (STUN и TURN с временными учётными данными).
    pub async fn turn_creds(&self) -> Result<Vec<IceServer>> {
        let v = self.request("turn.creds", json!({})).await?;
        Ok(serde_json::from_value(v["ice_servers"].clone()).unwrap_or_default())
    }
}

/// Сервер ICE в формате WebRTC.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct IceServer {
    pub urls: Vec<String>,
    #[serde(default)]
    pub username: String,
    #[serde(default)]
    pub credential: String,
}

async fn ws_task<S>(
    ws: tokio_tungstenite::WebSocketStream<S>,
    mut cmd_rx: mpsc::Receiver<Cmd>,
    ev_tx: mpsc::Sender<Value>,
) where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let (mut sink, mut stream) = ws.split();
    let mut pending: HashMap<u64, oneshot::Sender<Result<Value>>> = HashMap::new();
    let mut next_id: u64 = 1;
    let mut reason = String::from("соединение закрыто");
    loop {
        tokio::select! {
            cmd = cmd_rx.recv() => match cmd {
                Some(Cmd::Request(mut m, reply)) => {
                    let id = next_id;
                    next_id += 1;
                    m["id"] = json!(id);
                    if let Err(e) = sink.send(Message::text(m.to_string())).await {
                        let _ = reply.send(Err(Error::Net(e.to_string())));
                        reason = e.to_string();
                        break;
                    }
                    pending.insert(id, reply);
                }
                Some(Cmd::Close) | None => {
                    let _ = sink.send(Message::Close(None)).await;
                    break;
                }
            },
            msg = stream.next() => match msg {
                Some(Ok(Message::Text(t))) => {
                    let Ok(v) = serde_json::from_str::<Value>(t.as_str()) else { continue };
                    match v["t"].as_str() {
                        Some("ok") | Some("err") => {
                            if let Some(reply) = v["id"].as_u64().and_then(|id| pending.remove(&id)) {
                                let _ = reply.send(if v["t"] == "ok" { Ok(v) } else { Err(api_err(&v)) });
                            }
                        }
                        _ => {
                            if ev_tx.send(v).await.is_err() {
                                break;
                            }
                        }
                    }
                }
                Some(Ok(Message::Close(f))) => {
                    reason = f.map(|f| f.reason.as_str().to_owned()).unwrap_or_else(|| "сервер закрыл соединение".into());
                    break;
                }
                Some(Ok(_)) => {}
                Some(Err(e)) => {
                    reason = e.to_string();
                    break;
                }
                None => break,
            }
        }
    }
    for (_, p) in pending.drain() {
        let _ = p.send(Err(Error::Net(reason.clone())));
    }
    let _ = ev_tx.send(json!({"t": "disconnected", "reason": reason})).await;
}

/// Пауза перед повторным подключением: 1, 2, 4 … до 60 секунд, с разбросом ±20 %.
pub fn backoff(attempt: u32) -> Duration {
    let base = 1u64 << attempt.min(6);
    let ms = base.min(60) * 1000;
    let jitter = (crate::util::random_bytes::<2>()[0] as u64 * ms * 2 / 5) / 255;
    Duration::from_millis(ms - ms / 5 + jitter)
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn run(resp: &'static [u8]) -> Result<(u16, Vec<u8>)> {
        let (client, mut server) = tokio::io::duplex(64 * 1024);
        tokio::spawn(async move {
            let mut req = vec![0u8; 4096];
            let _ = server.read(&mut req).await;
            // Ответ частями, как по сети.
            for part in resp.chunks(7) {
                let _ = server.write_all(part).await;
                tokio::task::yield_now().await;
            }
        });
        exchange(client, b"GET / HTTP/1.1\r\n\r\n").await
    }

    #[tokio::test]
    async fn ответ_с_длиной() {
        let (st, body) = run(b"HTTP/1.1 200 OK\r\nContent-Length: 11\r\n\r\n{\"a\":12345}").await.unwrap();
        assert_eq!((st, body.as_slice()), (200, &b"{\"a\":12345}"[..]));
    }

    #[tokio::test]
    async fn ответ_chunked() {
        let (st, body) =
            run(b"HTTP/1.1 403 Forbidden\r\nTransfer-Encoding: chunked\r\n\r\n4\r\n{\"a\"\r\n3\r\n:1}\r\n0\r\n\r\n")
                .await
                .unwrap();
        assert_eq!((st, body.as_slice()), (403, &b"{\"a\":1}"[..]));
    }

    #[tokio::test]
    async fn оборванный_ответ() {
        assert!(run(b"HTTP/1.1 200 OK\r\nContent-Length: 50\r\n\r\n{}").await.is_err());
        assert!(run(b"HTTP/1.1 200").await.is_err());
    }
}
