//! Добавление устройства к аккаунту.
//!
//! Новое устройство: логин и пароль → сервер создаёт запрос → устройство показывает QR-код (или
//! код из 52 символов) → пользователь вводит 2 цифры с экрана доверенного устройства → по
//! защищённому каналу приходят ключ аккаунта и новый подписанный список → сервер выдаёт сеанс.
//!
//! Доверенное устройство: видит запрос → сканирует QR-код → показывает 2 цифры → сверяет ключи
//! нового устройства с запросом сервера → после подтверждения пользователем отправляет пакет и,
//! когда новое устройство его сохранило, подтверждает новый список на сервере.
//!
//! Обрывы связи: пока идёт привязка, пользователь переключается в другие приложения (переслать код),
//! телефон гасит экран, пропадает сеть. Новое устройство тогда подключается к тому же запросу снова,
//! а сервер досылает сообщения, которые оно пропустило (сообщения пронумерованы); доверенное устройство
//! после переподключения просит досылку (`link.sync`). Сервер с версией до 1.4 запрос при обрыве
//! отменяет — тогда, как и раньше, привязку нужно начать заново.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tokio::sync::mpsc;
use zeroize::Zeroizing;

use super::net::forward_link;
use super::{Acct, Core, Input, Internal, tracing_log};
use crate::account::{AccountKey, DeviceList, ListedDevice};
use crate::client::{DeviceInfo, Server, Ws, backoff};
use crate::device::DeviceIdentity;
use crate::link::{LinkBundle, LinkInitiator, LinkMsg, LinkRecipient};
use crate::sessions::SessionStore;
use crate::trust::ContactTrust;
use crate::util::random_bytes;
use crate::{Error, Result};

/// Это устройство привязывается к аккаунту.
pub(crate) struct NewLink {
    server: Server,
    fp: Option<String>,
    login: String,
    name: String,
    link_id: String,
    /// Секрет запроса: с ним устройство подключается к запросу снова после обрыва.
    secret: Zeroizing<String>,
    dev: DeviceIdentity,
    ws: Ws,
    /// Номер соединения: события прежних (оборвавшихся) соединений пропускаются.
    generation: u64,
    /// Соединение с сервером есть (нет — идёт переподключение).
    online: bool,
    /// Сколько сообщений доверенного устройства получено (сервер нумерует их с 1).
    got: u64,
    /// Сообщения доверенному устройству, не ушедшие из-за обрыва (уйдут после переподключения).
    outbox: Vec<String>,
    /// После этого времени переподключаться бессмысленно — запрос на сервере истёк.
    deadline: Instant,
    recipient: LinkRecipient,
    /// `qr` — ждём доверенное устройство, `code` — нужен проверочный код, `confirmed` — ждём
    /// подтверждения пользователем, `approving` — пакет получен, ждём сервер.
    phase: &'static str,
    qr: String,
    code: String,
    bundle: Option<(AccountKey, LinkBundle)>,
}

/// Запрос на привязку нового устройства (на доверенном устройстве).
pub(crate) struct Request {
    device: ListedDevice,
    name: String,
    platform: String,
    initiator: Option<LinkInitiator>,
    /// Новое устройство подтвердило код и прислало свои ключи (совпали с запросом сервера).
    confirmed: Option<ListedDevice>,
    /// Пакет отправлен; новый список (list, sig) уйдёт на сервер, когда новое устройство ответит `Done`.
    approved: Option<(String, String)>,
    /// Сколько сообщений нового устройства получено (сервер нумерует их с 1).
    got: u64,
}

#[derive(Default)]
pub(crate) struct LinkState {
    pub new: Option<NewLink>,
    pub requests: HashMap<String, Request>,
    /// Счётчик соединений нового устройства.
    generation: u64,
}

/// Запрос на сервере живёт 10 минут; переподключаться дольше незачем.
const LINK_LIFETIME: Duration = Duration::from_secs(11 * 60);

impl LinkState {
    /// Для `state`: идёт ли привязка этого устройства и на каком шаге.
    pub fn new_device_phase(&self) -> Value {
        match &self.new {
            None => Value::Null,
            Some(n) => json!({"phase": n.phase, "link_id": n.link_id, "qr": n.qr, "code": n.code, "login": n.login,
                               "online": n.online}),
        }
    }
}

fn relay_data(v: &Value) -> &str {
    v["data"].as_str().unwrap_or_default()
}

/// Сообщение с номером `seq` уже получено (`got`)? Иначе запоминает номер. Без номера (сервер до 1.4) —
/// новое.
fn seen_before(got: &mut u64, v: &Value) -> bool {
    match v["seq"].as_u64() {
        Some(seq) if seq <= *got => true,
        Some(seq) => {
            *got = seq;
            false
        }
        None => false,
    }
}

impl NewLink {
    /// Отправить сообщение доверенному устройству; при обрыве — после переподключения.
    async fn relay(&mut self, data: String) -> Result<()> {
        if !self.online {
            self.outbox.push(data);
            return Ok(());
        }
        match self.ws.request("link.relay", json!({"data": &data})).await {
            Ok(_) => Ok(()),
            Err(Error::Net(e)) => {
                tracing_log(&format!("привязка: сообщение не ушло ({e}) — отправлю после переподключения"));
                self.outbox.push(data);
                Ok(())
            }
            Err(e) => Err(e),
        }
    }

    /// Закрыть соединение; `cancel` — сообщить серверу, что привязка отменена (иначе запрос ждал бы
    /// возвращения устройства ещё несколько минут).
    async fn close(self, cancel: bool) {
        if cancel && self.online {
            let _ = tokio::time::timeout(Duration::from_secs(3), self.ws.request("link.cancel", json!({}))).await;
        }
        self.ws.close().await;
    }
}

impl Core {
    // ---------- новое устройство ----------

    pub async fn link_start(&mut self, b: &Value) -> Result<Value> {
        if self.acct.is_some() {
            return Err(Error::Invalid("на этом устройстве уже есть аккаунт".into()));
        }
        if let Some(n) = self.link.new.take() {
            n.close(true).await;
        }
        let s = |k: &str| b[k].as_str().unwrap_or_default().trim().to_owned();
        let fp = Some(s("fp")).filter(|f| !f.is_empty());
        let server = Server::new(&s("server"), fp.as_deref())?;
        let login = s("login").trim_start_matches('@').to_lowercase();
        if login.is_empty() {
            return Err(Error::Invalid("укажите логин".into()));
        }
        let dev = DeviceIdentity::generate();
        let name = self.device_name(b);
        let info = DeviceInfo { name: name.clone(), platform: self.cfg.platform.clone() };
        let (link_id, secret) = server.link_start(&login, &s("password"), &dev, &info).await?;
        let (ws, _auth, events) = server.connect_link_ws(&link_id, &secret, 0).await?;
        self.link.generation += 1;
        let generation = self.link.generation;
        forward_link(events, self.tx.clone(), generation);
        let recipient = LinkRecipient::new(&link_id, &login);
        let (qr, code) = (recipient.qr(), recipient.manual_code());
        tracing_log(&format!("привязка к {login}: запрос {link_id}"));
        self.link.new = Some(NewLink {
            server,
            fp,
            login,
            name,
            link_id,
            secret: Zeroizing::new(secret),
            dev,
            ws,
            generation,
            online: true,
            got: 0,
            outbox: vec![],
            deadline: Instant::now() + LINK_LIFETIME,
            recipient,
            phase: "qr",
            qr,
            code,
            bundle: None,
        });
        let v = self.link.new_device_phase();
        self.emit("link.qr", v.clone());
        Ok(v)
    }

    /// Пользователь ввёл 2 цифры с экрана доверенного устройства.
    pub async fn link_code(&mut self, code: &str) -> Result<Value> {
        let n = self.link.new.as_mut().ok_or_else(|| Error::Invalid("привязка не начата".into()))?;
        if n.phase != "code" {
            return Err(Error::Invalid("код пока не нужен — дождитесь доверенного устройства".into()));
        }
        if let Err(e) = n.recipient.confirm_code(code) {
            // Канал закрыт: перебирать коды нельзя, привязку нужно начать заново.
            if let Some(n) = self.link.new.take() {
                n.close(true).await;
            }
            self.emit_state();
            return Err(e);
        }
        let msg = LinkMsg::Confirmed { device: n.dev.listed(), name: n.name.clone() };
        let data = n.recipient.send(&msg)?;
        n.phase = "confirmed";
        if let Err(e) = n.relay(data).await {
            if let Some(n) = self.link.new.take() {
                n.close(true).await;
            }
            self.emit_state();
            return Err(e);
        }
        let v = self.link.new_device_phase();
        self.emit("link.progress", v.clone());
        Ok(v)
    }

    pub async fn link_cancel(&mut self) -> Result<Value> {
        if let Some(n) = self.link.new.take() {
            tracing_log(&format!("привязка {}: отменена", n.link_id));
            n.close(true).await;
        }
        Ok(self.state_json())
    }

    /// События сервера для нового устройства.
    pub async fn on_link_server(&mut self, v: Value) -> Result<()> {
        // События прежнего соединения (оборвалось, вместо него уже новое) не трогают привязку.
        let generation = v["_gen"].as_u64().unwrap_or(0);
        if self.link.new.as_ref().is_none_or(|n| n.generation != generation) {
            return Ok(());
        }
        let Some(mut n) = self.link.new.take() else { return Ok(()) };
        match self.link_new_event(&mut n, &v).await {
            Ok(true) => {
                self.link.new = Some(n);
                Ok(())
            }
            Ok(false) => {
                n.close(false).await;
                self.emit_state();
                Ok(())
            }
            Err(e) => {
                n.close(true).await;
                self.emit_state();
                Err(e)
            }
        }
    }

    /// Соединение нового устройства оборвалось: подключаться к тому же запросу снова, пока он жив.
    fn link_reconnect(&self, n: &NewLink) {
        let (server, link_id, secret) = (n.server.clone(), n.link_id.clone(), n.secret.clone());
        let (seen, deadline, tx) = (n.got, n.deadline, self.tx.clone());
        tokio::spawn(async move {
            let mut attempt = 0;
            let result = loop {
                tokio::time::sleep(backoff(attempt).min(Duration::from_secs(10))).await;
                match server.connect_link_ws(&link_id, &secret, seen).await {
                    Ok((ws, _, events)) => break Ok((ws, events)),
                    // Сервер ответил: запроса нет (истёк, отменён, сервер до 1.4 удалил его при обрыве).
                    Err(e @ Error::Api { .. }) => break Err(e),
                    Err(e) if Instant::now() > deadline => break Err(e),
                    Err(e) => {
                        tracing_log(&format!("привязка: переподключение не удалось ({e}), пробую снова"));
                        attempt += 1;
                    }
                }
            };
            let _ = tx.send(Input::Internal(Internal::LinkWs { link_id, result: Box::new(result) }));
        });
    }

    /// Итог переподключения нового устройства.
    pub(crate) async fn link_reconnected(&mut self, link_id: &str, result: Result<(Ws, mpsc::Receiver<Value>)>) {
        let current = self.link.new.as_ref().is_some_and(|n| n.link_id == link_id && !n.online);
        match result {
            Ok((ws, events)) if current => {
                self.link.generation += 1;
                let generation = self.link.generation;
                forward_link(events, self.tx.clone(), generation);
                let Some(n) = self.link.new.as_mut() else { return };
                let old = std::mem::replace(&mut n.ws, ws);
                old.close().await;
                n.generation = generation;
                n.online = true;
                tracing_log(&format!("привязка {link_id}: снова на связи с сервером"));
                let mut failed = None;
                for data in std::mem::take(&mut n.outbox) {
                    if let Err(e) = n.relay(data).await {
                        failed = Some(e);
                        break;
                    }
                }
                if let Some(e) = failed {
                    tracing_log(&format!("привязка {link_id}: {e}"));
                    if let Some(n) = self.link.new.take() {
                        n.close(true).await;
                    }
                    self.emit("link.error", json!({"message": e.to_string()}));
                    self.emit_state();
                    return;
                }
                self.emit("link.net", json!({"online": true}));
            }
            Ok((ws, _)) => ws.close().await,
            Err(e) if current => {
                tracing_log(&format!("привязка {link_id}: переподключиться не удалось: {e}"));
                if let Some(n) = self.link.new.take() {
                    n.close(false).await;
                }
                let message = match e {
                    Error::Api { .. } => "запрос на привязку истёк или отменён — начните заново",
                    _ => "нет связи с сервером — начните заново",
                };
                self.emit("link.error", json!({"message": message}));
                self.emit_state();
            }
            Err(_) => {}
        }
    }

    /// `Ok(false)` — привязка закончилась.
    async fn link_new_event(&mut self, n: &mut NewLink, v: &Value) -> Result<bool> {
        match v["t"].as_str().unwrap_or_default() {
            "link.relay" if seen_before(&mut n.got, v) => {}
            "link.relay" => match n.phase {
                "qr" => {
                    n.recipient.receive_initial(relay_data(v))?;
                    n.phase = "code";
                    self.emit("link.need_code", json!({"link_id": n.link_id}));
                }
                "confirmed" => match n.recipient.receive(relay_data(v))? {
                    LinkMsg::Bundle(bundle) => {
                        let key = bundle.verify(&n.dev.listed(), &n.login)?;
                        n.bundle = Some((key, *bundle));
                        n.phase = "approving";
                        let done = n.recipient.send(&LinkMsg::Done)?;
                        n.relay(done).await?;
                        self.emit("link.progress", json!({"phase": "approving", "link_id": n.link_id}));
                    }
                    LinkMsg::Abort { reason } => {
                        self.emit("link.rejected", json!({"message": reason}));
                        return Ok(false);
                    }
                    other => tracing_log(&format!("привязка: неожиданное сообщение {other:?}")),
                },
                _ => {}
            },
            "link.approved" => {
                self.link_finish(n, v)?;
                return Ok(false);
            }
            "link.rejected" => {
                self.emit("link.rejected", json!({"message": "запрос отклонён на доверенном устройстве"}));
                return Ok(false);
            }
            "closed" => match v["reason"].as_str().unwrap_or_default() {
                "link_expired" => {
                    self.emit("link.error", json!({"message": "время ожидания истекло — начните заново"}));
                    return Ok(false);
                }
                "link_rejected" => {
                    self.emit("link.rejected", json!({"message": "запрос отклонён"}));
                    return Ok(false);
                }
                "link_done" if n.phase != "approving" => return Ok(false),
                // Остальное (перезапуск сервера и т. п.) — ждём обрыва и переподключаемся.
                _ => {}
            },
            "disconnected" => {
                if Instant::now() > n.deadline {
                    self.emit("link.error", json!({"message": "время ожидания истекло — начните заново"}));
                    return Ok(false);
                }
                tracing_log(&format!("привязка {}: связь с сервером прервалась — переподключаюсь", n.link_id));
                n.online = false;
                self.emit("link.net", json!({"online": false}));
                self.link_reconnect(n);
            }
            _ => {}
        }
        Ok(true)
    }

    /// Сервер принял новый список: сохранить аккаунт и подключиться как обычное устройство.
    fn link_finish(&mut self, n: &mut NewLink, v: &Value) -> Result<()> {
        let (key, bundle) = n.bundle.take().ok_or_else(|| Error::Invalid("ключи аккаунта не получены".into()))?;
        if v["device_id"].as_str() != Some(n.dev.id.as_str()) {
            return Err(Error::Invalid("сервер одобрил другое устройство".into()));
        }
        let token = v["token"].as_str().unwrap_or_default().to_owned();
        let user_id = v["user"]["id"].as_str().filter(|s| !s.is_empty()).unwrap_or(&bundle.user_id).to_owned();
        let pubkey = key.public_b64();
        let own = ContactTrust::first_use(&bundle.login, &pubkey, &bundle.list, &bundle.sig, Some(pubkey.as_str()))?;
        let dev = std::mem::replace(&mut n.dev, DeviceIdentity::generate());
        self.acct = Some(Acct {
            login: bundle.login.clone(),
            user_id,
            server_addr: n.server.addr(),
            fp: n.fp.clone(),
            dev,
            account: key,
            sessions: SessionStore::new(),
            pickle_key: Zeroizing::new(random_bytes::<32>()),
            token,
            own,
        });
        self.server = Some(n.server.clone());
        self.settings.cleanup = bundle.state.cleanup;
        self.save_settings()?;
        self.save_acct()?;
        self.save_olm()?;
        tracing_log(&format!("устройство привязано к {}", bundle.login));
        self.net_connect_soon(Duration::ZERO);
        self.emit("link.done", self.state_json());
        Ok(())
    }

    // ---------- доверенное устройство ----------

    /// События привязки на доверенном устройстве (через основное соединение с сервером).
    pub async fn on_link_trusted(&mut self, v: Value) -> Result<()> {
        let link_id = v["link_id"].as_str().unwrap_or_default().to_owned();
        if let Err(e) = self.link_trusted_event(&link_id, &v).await {
            tracing_log(&format!("привязка {link_id}: {e}"));
            self.link.requests.remove(&link_id);
            self.emit("link.error", json!({"link_id": link_id, "message": e.to_string()}));
        }
        Ok(())
    }

    async fn link_trusted_event(&mut self, link_id: &str, v: &Value) -> Result<()> {
        match v["t"].as_str().unwrap_or_default() {
            "link.request" => {
                let d = &v["device"];
                let s = |k: &str| d[k].as_str().unwrap_or_default().to_owned();
                let device = ListedDevice { id: s("id"), curve: s("curve"), ed: s("ed") };
                let (name, platform) = (s("name"), s("platform"));
                // Сервер присылает действующие запросы при каждом подключении: известный — не новость
                // для пользователя, но если сопряжение уже идёт, просим дослать пропущенное.
                if let Some(req) = self.link.requests.get(link_id) {
                    let resume = req.initiator.is_some().then_some(req.got);
                    if let Some(seen) = resume
                        && let Err(e) = self.ws()?.request("link.sync", json!({"link_id": link_id, "seen": seen})).await
                    {
                        tracing_log(&format!("привязка {link_id}: досылка не запрошена: {e}"));
                    }
                    return Ok(());
                }
                self.emit(
                    "link.request",
                    json!({"link_id": link_id, "name": name, "platform": platform, "device_id": device.id,
                           "expires_in": v["expires_in"]}),
                );
                self.link.requests.insert(
                    link_id.to_owned(),
                    Request { device, name, platform, initiator: None, confirmed: None, approved: None, got: 0 },
                );
            }
            "link.relay" => {
                let Some(mut req) = self.link.requests.remove(link_id) else { return Ok(()) };
                if req.initiator.is_none() || seen_before(&mut req.got, v) {
                    self.link.requests.insert(link_id.to_owned(), req);
                    return Ok(());
                }
                let Some(init) = req.initiator.as_mut() else { return Ok(()) };
                match init.receive(relay_data(v))? {
                    LinkMsg::Confirmed { device, name } => {
                        LinkInitiator::check_device(&device, &req.device)?;
                        req.confirmed = Some(device);
                        let shown = if req.name.is_empty() { name } else { req.name.clone() };
                        self.emit(
                            "link.confirm",
                            json!({"link_id": link_id, "name": shown, "platform": req.platform, "device_id": req.device.id}),
                        );
                        self.link.requests.insert(link_id.to_owned(), req);
                    }
                    LinkMsg::Done => {
                        let (list, sig) =
                            req.approved.take().ok_or_else(|| Error::Invalid("пакет ещё не отправлен".into()))?;
                        self.ws()?
                            .request("link.approve", json!({"link_id": link_id, "list": list, "sig": sig}))
                            .await?;
                        tracing_log(&format!("привязка {link_id}: устройство {} добавлено", req.device.id));
                        self.refresh_own().await?;
                        self.emit("link.done", json!({"link_id": link_id, "device_id": req.device.id}));
                        self.emit("devices", json!({}));
                    }
                    LinkMsg::Abort { reason } => {
                        self.emit("link.error", json!({"link_id": link_id, "message": reason}));
                    }
                    other => {
                        tracing_log(&format!("привязка: неожиданное сообщение {other:?}"));
                        self.link.requests.insert(link_id.to_owned(), req);
                    }
                }
            }
            "link.cancelled" if self.link.requests.remove(link_id).is_some() => {
                self.emit("link.cancelled", json!({"link_id": link_id}));
            }
            _ => {}
        }
        Ok(())
    }

    /// Пользователь отсканировал QR-код нового устройства (или ввёл его код вручную).
    pub async fn link_accept(&mut self, link_id: &str, code: &str) -> Result<Value> {
        let login = self.acct()?.login.clone();
        let pending = Some(link_id).filter(|s| !s.is_empty());
        let (init, initial) = LinkInitiator::start(code, pending, &login)?;
        let id = init.link_id().to_owned();
        if !self.link.requests.contains_key(&id) {
            return Err(Error::Invalid("запрос на привязку не найден или истёк".into()));
        }
        self.ws()?.request("link.relay", json!({"link_id": id, "data": initial})).await?;
        let check = init.check_code();
        if let Some(req) = self.link.requests.get_mut(&id) {
            req.initiator = Some(init);
        }
        Ok(json!({"link_id": id, "check_code": check}))
    }

    /// Пользователь подтвердил добавление: отправить ключ аккаунта и новый список.
    pub async fn link_approve(&mut self, link_id: &str) -> Result<Value> {
        let a = self.acct()?;
        let req = self.link.requests.get(link_id).ok_or_else(|| Error::Invalid("запрос не найден или истёк".into()))?;
        let device =
            req.confirmed.clone().ok_or_else(|| Error::Invalid("новое устройство ещё не подтвердило код".into()))?;
        let mut devices = a.own.devices.clone();
        if !devices.iter().any(|d| d.id == device.id) {
            devices.push(device);
        }
        let new_list = DeviceList::new(&a.login, a.own.list_version + 1, devices).sign(&a.account);
        let bundle = LinkInitiator::bundle(&a.account, &a.login, &a.user_id, &new_list, self.account_state());
        let wire = new_list.to_wire();
        let req = self.link.requests.get_mut(link_id).ok_or_else(|| Error::Invalid("запрос не найден".into()))?;
        let init = req.initiator.as_mut().ok_or_else(|| Error::Invalid("канал привязки не открыт".into()))?;
        let data = init.send(&bundle)?;
        req.approved = Some(wire);
        self.ws()?.request("link.relay", json!({"link_id": link_id, "data": data})).await?;
        Ok(json!({}))
    }

    pub async fn link_reject(&mut self, link_id: &str) -> Result<Value> {
        if let Some(mut req) = self.link.requests.remove(link_id)
            && let Some(init) = req.initiator.as_mut()
            && let Ok(data) = init.send(&LinkMsg::Abort { reason: "запрос отклонён".into() })
            && let Ok(ws) = self.ws()
        {
            let _ = ws.request("link.relay", json!({"link_id": link_id, "data": data})).await;
        }
        self.ws()?.request("link.reject", json!({"link_id": link_id})).await?;
        Ok(json!({}))
    }
}
