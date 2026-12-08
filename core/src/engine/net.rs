//! Связь с сервером-координатором: подключение, переподключение, события сервера.

use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tokio::sync::mpsc;

use super::{Core, Input, Internal, tracing_log};
use crate::client::{Ws, backoff};
use crate::trust::TrustEvent;
use crate::{Error, Result};

#[derive(Default)]
pub(crate) struct NetState {
    pub connecting: bool,
    pub next_try: Option<Instant>,
    pub attempt: u32,
    /// Номер текущего соединения с сервером: события старых соединений (например, их
    /// `disconnected` после переподключения) не должны трогать новое.
    pub generation: u64,
    /// Временный пароль: сервер разрешает только смену пароля.
    pub must_change_password: bool,
}

fn forward(mut events: mpsc::Receiver<Value>, tx: mpsc::UnboundedSender<Input>, link: bool, generation: u64) {
    tokio::spawn(async move {
        while let Some(mut v) = events.recv().await {
            v["_gen"] = json!(generation);
            let input = if link { Input::LinkServer(v) } else { Input::Server(v) };
            if tx.send(input).is_err() {
                break;
            }
        }
    });
}

/// События соединения нового устройства; `generation` — номер соединения (после обрыва их несколько).
pub(crate) fn forward_link(events: mpsc::Receiver<Value>, tx: mpsc::UnboundedSender<Input>, generation: u64) {
    forward(events, tx, true, generation);
}

impl Core {
    pub fn net_connect_soon(&mut self, d: Duration) {
        self.net.next_try = Some(Instant::now() + d);
    }

    pub async fn net_tick(&mut self) -> Result<()> {
        if self.acct.is_none() || self.need_password || self.net.connecting {
            return Ok(());
        }
        if self.ws.as_ref().is_some_and(|w| w.is_open()) {
            // Учётные данные TURN живут сутки — обновляем раз в 6 часов.
            if !self.net.must_change_password && self.ice_at.is_none_or(|t| t.elapsed() > Duration::from_secs(6 * 3600))
            {
                self.refresh_ice().await;
            }
            return Ok(());
        }
        if self.ws.is_some() {
            // Соединение закрылось без события — переподключаемся.
            self.ws = None;
            self.emit_state();
            self.net_connect_soon(backoff(self.net.attempt));
        }
        let due = self.net.next_try.is_some_and(|t| Instant::now() >= t);
        if !due {
            return Ok(());
        }
        self.net.next_try = None;
        self.net.connecting = true;
        let (Some(server), Ok(a)) = (self.server.clone(), self.acct()) else { return Ok(()) };
        let token = a.token.clone();
        let tx = self.tx.clone();
        tokio::spawn(async move {
            let msg = match server.connect_ws(&token).await {
                Ok((ws, auth, events)) => Internal::WsReady { ws, auth, events },
                Err(e) => Internal::WsFailed(e),
            };
            let _ = tx.send(Input::Internal(msg));
        });
        Ok(())
    }

    pub fn net_failed(&mut self, e: Error) -> Result<()> {
        self.net.connecting = false;
        tracing_log(&format!("сервер недоступен: {e}"));
        if matches!(&e, Error::Api { code, .. } if code == "unauthorized" || code == "password_change_required") {
            // Сеанс недействителен — нужен пароль (вход заново с подписью устройства).
            self.need_password = true;
            self.emit("auth.required", json!({"message": e.to_string()}));
        } else {
            self.net.attempt = self.net.attempt.saturating_add(1);
            self.net_connect_soon(backoff(self.net.attempt));
        }
        self.emit_state();
        Ok(())
    }

    pub fn emit_state(&self) {
        self.emit("state", self.state_json());
    }

    pub async fn net_ready(&mut self, ws: Ws, auth: Value, events: mpsc::Receiver<Value>) -> Result<()> {
        self.net.connecting = false;
        self.net.attempt = 0;
        self.net.generation += 1;
        forward(events, self.tx.clone(), false, self.net.generation);
        if let Some(old) = self.ws.replace(ws.clone()) {
            old.close().await;
        }
        tracing_log("связь с сервером установлена");
        self.net.must_change_password = auth["must_change_password"].as_bool().unwrap_or(false);
        if self.net.must_change_password {
            // Пароль сброшен администратором: до смены пароля сервер ничего другого не выполнит.
            self.emit_state();
            self.emit("password.change_required", json!({}));
            return Ok(());
        }

        // Одноразовые ключи.
        let count = auth["otk_count"].as_u64().unwrap_or(0) as usize;
        self.upload_keys(count).await?;

        // Свои устройства и собеседники — проверить подписанные списки.
        self.refresh_own().await?;
        let logins: Vec<String> = self.contacts.keys().cloned().collect();
        for login in logins {
            if let Err(e) = self.refresh_contact(&login).await {
                tracing_log(&format!("контакт {login}: {e}"));
            }
        }
        self.presence_sub().await?;
        self.refresh_ice().await;
        self.state_pull().await;
        self.emit_state();
        self.emit("contacts", json!({}));
        Ok(())
    }

    pub async fn upload_keys(&mut self, on_server: usize) -> Result<()> {
        let fallback_new = self.store.kv_get("fallback_published")?.is_none();
        let ws = self.ws()?.clone();
        let a = self.acct_mut()?;
        let otks = a.dev.one_time_keys_to_upload(on_server);
        let fallback = a.dev.fallback_key(fallback_new);
        if otks.is_empty() && fallback.is_none() {
            return Ok(());
        }
        ws.upload_keys(&otks, fallback.as_ref()).await?;
        self.acct_mut()?.dev.mark_published();
        self.store.kv_put("fallback_published", b"1")?;
        self.save_olm()
    }

    pub(crate) async fn refresh_ice(&mut self) {
        let Ok(ws) = self.ws() else { return };
        match ws.turn_creds().await {
            Ok(ice) => {
                self.ice = ice;
                self.ice_at = Some(Instant::now());
            }
            Err(e) => tracing_log(&format!("TURN: {e}")),
        }
    }

    /// Подписка на онлайн-статус: свой аккаунт и все контакты.
    pub async fn presence_sub(&mut self) -> Result<()> {
        let Ok(ws) = self.ws() else { return Ok(()) };
        let ws = ws.clone();
        let mut users: Vec<String> =
            self.contacts.values().map(|c| c.user_id.clone()).filter(|u| !u.is_empty()).collect();
        users.push(self.acct()?.user_id.clone());
        let online = ws.presence_sub(&users).await?;
        self.online.clear();
        if let Some(m) = online.as_object() {
            for (u, devs) in m {
                let devs: Vec<String> = serde_json::from_value(devs.clone()).unwrap_or_default();
                self.online.insert(u.clone(), devs);
            }
        }
        Ok(())
    }

    /// Свой подписанный список устройств с сервера.
    pub async fn refresh_own(&mut self) -> Result<()> {
        let ws = self.ws()?.clone();
        let user_id = self.acct()?.user_id.clone();
        let u = ws.user_by_id(&user_id).await?;
        let (k, l, s) = user_fields(&u);
        let ev = self.acct_mut()?.own.update(k, l, s);
        match ev {
            TrustEvent::NoChange => {}
            TrustEvent::DevicesChanged { removed, .. } => {
                for d in removed {
                    self.forget_device(&d).await;
                }
                self.save_acct()?;
                self.emit("devices", json!({}));
            }
            other => {
                tracing_log(&format!("свой список устройств: {other:?}"));
                self.emit("security", json!({"login": self.acct()?.login, "event": format!("{other:?}")}));
            }
        }
        // Это устройство исключено из списка — его отозвали.
        let me = self.acct()?.dev.id.clone();
        if self.acct()?.own.device(&me).is_none() {
            self.emit("revoked", json!({}));
        }
        Ok(())
    }

    pub async fn on_server(&mut self, v: Value) -> Result<()> {
        let t = v["t"].as_str().unwrap_or_default();
        if v["_gen"].as_u64() != Some(self.net.generation) {
            // Событие закрытого соединения.
            return Ok(());
        }
        match t {
            "disconnected" => {
                tracing_log(&format!("связь с сервером потеряна: {}", v["reason"]));
                self.ws = None;
                self.emit_state();
                self.net.attempt = self.net.attempt.saturating_add(1);
                self.net_connect_soon(backoff(self.net.attempt.min(1)));
            }
            "presence" => {
                let user = v["user"].as_str().unwrap_or_default().to_owned();
                let devs: Vec<String> = serde_json::from_value(v["devices"].clone()).unwrap_or_default();
                self.on_presence(&user, devs).await?;
            }
            "signal" => {
                let from = v["from"].as_str().unwrap_or_default().to_owned();
                let dev = v["from_device"].as_str().unwrap_or_default().to_owned();
                let data = v["data"].as_str().unwrap_or_default().to_owned();
                self.on_signal(&from, &dev, &data).await?;
            }
            "devices.changed" => {
                let user = v["user"].as_str().unwrap_or_default().to_owned();
                if user == self.acct()?.user_id {
                    self.refresh_own().await?;
                } else if let Some(login) = self.by_user.get(&user).cloned() {
                    self.refresh_contact(&login).await?;
                }
            }
            "state.changed" => self.state_pull().await,
            "link.request" | "link.relay" | "link.cancelled" => self.on_link_trusted(v).await?,
            "closed" => {
                let reason = v["reason"].as_str().unwrap_or_default();
                tracing_log(&format!("сервер закрыл сеанс: {reason}"));
                match reason {
                    "revoked" | "deleted" | "reset" | "blocked" | "session_ended" => {
                        self.need_password = reason == "session_ended" || reason == "blocked";
                        self.emit("closed", json!({"reason": reason}));
                    }
                    _ => {}
                }
            }
            _ => {}
        }
        Ok(())
    }

    /// Сеть сменилась (Wi-Fi → мобильная и т. п.): переподключиться сразу.
    pub async fn net_changed(&mut self) {
        if let Some(ws) = self.ws.take() {
            ws.close().await;
        }
        self.net.attempt = 0;
        self.net_connect_soon(Duration::ZERO);
        self.peers_network_changed().await;
        self.emit_state();
    }

    pub async fn account_relogin(&mut self, password: &str) -> Result<Value> {
        let server = self.server.clone().ok_or_else(|| Error::Invalid("нет сервера".into()))?;
        let sess = {
            let a = self.acct()?;
            server.login(&a.login, password, &a.dev).await?
        };
        self.acct_mut()?.token = sess.token;
        self.save_acct()?;
        self.need_password = false;
        self.net_connect_soon(Duration::ZERO);
        Ok(self.state_json())
    }
}

/// (account_key, list, sig) из ответа `user.get`.
pub(crate) fn user_fields(u: &Value) -> (&str, &str, &str) {
    (
        u["account_key"].as_str().unwrap_or_default(),
        u["list"].as_str().unwrap_or_default(),
        u["sig"].as_str().unwrap_or_default(),
    )
}
