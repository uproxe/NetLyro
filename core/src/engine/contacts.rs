//! Аккаунт, контакты, свои устройства, общее состояние аккаунта на сервере.

use std::time::Duration;

use serde_json::{Value, json};
use zeroize::Zeroizing;

use super::net::user_fields;
use super::{Acct, Contact, Core, tracing_log};
use crate::account::{AccountKey, DeviceList};
use crate::client::{DeviceInfo, Server};
use crate::device::DeviceIdentity;
use crate::safety::{ContactLink, format_code, safety_code};
use crate::sessions::SessionStore;
use crate::state::{AccountState, StateContact};
use crate::trust::{ContactTrust, TrustEvent};
use crate::util::{now_ms, random_bytes};
use crate::{Error, Result};

/// Разбор ссылки-приглашения `netlyro://join?s=…&t=…&fp=…` или `netlyro://server?s=…&fp=…`.
pub(crate) fn parse_join_link(url: &str) -> Result<Value> {
    let u = url.trim();
    let rest = u
        .strip_prefix("netlyro://join?")
        .or_else(|| u.strip_prefix("netlyro://server?"))
        .ok_or_else(|| Error::Invalid("это не ссылка-приглашение NetLyro".into()))?;
    let mut out = json!({"server": "", "invite": "", "fp": ""});
    for pair in rest.split('&') {
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        let v = pct_decode(v);
        match k {
            "s" => out["server"] = json!(v),
            "t" => out["invite"] = json!(v),
            "fp" => out["fp"] = json!(v),
            _ => {}
        }
    }
    if out["server"].as_str().unwrap_or_default().is_empty() {
        return Err(Error::Invalid("в ссылке нет адреса сервера".into()));
    }
    Ok(out)
}

fn pct_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%'
            && i + 2 < b.len()
            && let Ok(v) = u8::from_str_radix(std::str::from_utf8(&b[i + 1..i + 3]).unwrap_or("zz"), 16)
        {
            out.push(v);
            i += 3;
            continue;
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

impl Core {
    /// Новый аккаунт с этим устройством.
    pub async fn account_create(&mut self, b: &Value) -> Result<Value> {
        if self.acct.is_some() {
            return Err(Error::Invalid("аккаунт уже есть на этом устройстве".into()));
        }
        let s = |k: &str| b[k].as_str().unwrap_or_default().trim().to_owned();
        let (addr, fp, login, password) = (s("server"), s("fp"), s("login").to_lowercase(), s("password"));
        let fp = Some(fp).filter(|f| !f.is_empty());
        let server = Server::new(&addr, fp.as_deref())?;
        let account = AccountKey::generate();
        let dev = DeviceIdentity::generate();
        let info = DeviceInfo { name: self.device_name(b), platform: self.cfg.platform.clone() };
        let invite = Some(s("invite")).filter(|i| !i.is_empty());
        let sess = server.register(&login, &password, invite.as_deref(), &account, &dev, &info).await?;
        let (list, sig) = DeviceList::new(&login, 1, vec![dev.listed()]).sign(&account).to_wire();
        let own =
            ContactTrust::first_use(&login, &account.public_b64(), &list, &sig, Some(account.public_b64().as_str()))?;
        self.acct = Some(Acct {
            login: sess.login.clone(),
            user_id: sess.user_id.clone(),
            server_addr: server.addr(),
            fp,
            dev,
            account,
            sessions: SessionStore::new(),
            pickle_key: Zeroizing::new(random_bytes::<32>()),
            token: sess.token,
            own,
        });
        self.server = Some(server);
        self.save_acct()?;
        self.save_olm()?;
        self.net_connect_soon(Duration::ZERO);
        Ok(self.state_json())
    }

    pub fn device_name(&self, b: &Value) -> String {
        b["device_name"].as_str().map(str::trim).filter(|s| !s.is_empty()).unwrap_or(&self.cfg.device_name).to_owned()
    }

    /// Выйти: удалить аккаунт с этого устройства (база очищается). Устройство остаётся в списке,
    /// пока его не отзовут с другого устройства.
    pub async fn account_logout(&mut self) -> Result<Value> {
        self.peers_close_all().await;
        if let Some(ws) = self.ws.take() {
            ws.close().await;
        }
        let c = self.store.conn();
        c.execute_batch(
            "DELETE FROM kv; DELETE FROM contacts; DELETE FROM olm_sessions; DELETE FROM messages; DELETE FROM outbox;
             DELETE FROM seen_envelopes; DELETE FROM journal; DELETE FROM pending; DELETE FROM files; DELETE FROM tombstones;
             VACUUM;",
        )?;
        self.acct = None;
        self.server = None;
        self.contacts.clear();
        self.by_user.clear();
        self.online.clear();
        self.need_password = false;
        self.sync = Default::default();
        self.emit_state();
        Ok(self.state_json())
    }

    // ---------- контакты ----------

    pub fn contacts_json(&self) -> Value {
        let mut v: Vec<Value> = self.contacts.values().map(|c| self.contact_json(c)).collect();
        v.sort_by(|a, b| a["name"].as_str().unwrap_or_default().cmp(b["name"].as_str().unwrap_or_default()));
        json!(v)
    }

    pub fn contact_json(&self, c: &Contact) -> Value {
        let online = self.online.get(&c.user_id).is_some_and(|d| !d.is_empty());
        json!({
            "login": c.trust.login,
            "user_id": c.user_id,
            "name": if c.name.is_empty() { &c.trust.login } else { &c.name },
            "verified": c.trust.verified,
            "key_changed": c.trust.pending_key.is_some(),
            "devices": c.trust.devices.len(),
            "online": online,
            "avatar": self.avatar_id(&c.trust.login),
        })
    }

    /// Добавить по логину или по личной ссылке (`netlyro://contact?…`, ключ сверяется).
    pub async fn contact_add(&mut self, b: &Value) -> Result<Value> {
        let input = b["login"].as_str().or(b["url"].as_str()).unwrap_or_default().trim().to_owned();
        let (login, expected) = if input.starts_with("netlyro://contact") {
            let link = ContactLink::parse(&input)?;
            let mine = self.acct()?.server_addr.clone();
            let theirs = Server::new(&link.server, None)?.addr();
            if theirs != mine {
                return Err(Error::Invalid(format!("контакт зарегистрирован на другом сервере ({theirs})")));
            }
            (link.login, Some(link.account_key))
        } else {
            (input.trim_start_matches('@').to_lowercase(), None)
        };
        if login.is_empty() {
            return Err(Error::Invalid("укажите логин".into()));
        }
        if login == self.acct()?.login {
            return Err(Error::Invalid("это ваш собственный аккаунт".into()));
        }
        if self.contacts.contains_key(&login) {
            if let Some(k) = &expected {
                self.contact_verify(&login, Some(k.as_str()))?;
            }
            return Ok(self.contact_json(&self.contacts[&login]));
        }
        let u = self.ws()?.user_by_login(&login).await?;
        self.contact_from_user(&u, expected.as_deref(), b["name"].as_str().unwrap_or_default()).await
    }

    /// Новый контакт по ответу `user.get`.
    pub async fn contact_from_user(&mut self, u: &Value, expected_key: Option<&str>, name: &str) -> Result<Value> {
        let login = u["login"].as_str().unwrap_or_default().to_owned();
        let user_id = u["id"].as_str().unwrap_or_default().to_owned();
        let (k, l, s) = user_fields(u);
        let trust = ContactTrust::first_use(&login, k, l, s, expected_key)?;
        let c = Contact { trust, user_id: user_id.clone(), name: name.trim().to_owned() };
        self.db().contact_save(&c.trust, &c.user_id, &c.name, now_ms())?;
        self.by_user.insert(user_id, login.clone());
        self.contacts.insert(login.clone(), c);
        let _ = self.presence_sub().await;
        Box::pin(self.state_push()).await;
        self.emit("contacts", json!({}));
        Ok(self.contact_json(&self.contacts[&login]))
    }

    pub fn contact_rename(&mut self, login: &str, name: &str) -> Result<Value> {
        let c = self.contacts.get_mut(login).ok_or_else(|| Error::Invalid("нет такого контакта".into()))?;
        c.name = name.trim().to_owned();
        let (t, u, n) = (c.trust.clone(), c.user_id.clone(), c.name.clone());
        self.db().contact_save(&t, &u, &n, now_ms())?;
        self.emit("contacts", json!({}));
        Ok(json!({}))
    }

    pub async fn contact_remove(&mut self, login: &str, clear: bool) -> Result<Value> {
        let Some(c) = self.contacts.remove(login) else { return Ok(json!({})) };
        self.by_user.remove(&c.user_id);
        self.db().contact_delete(login)?;
        self.avatar_forget(login);
        for d in &c.trust.devices {
            self.forget_device(&d.id).await;
        }
        if clear {
            self.db().chat_clear(login, now_ms())?;
        }
        let _ = self.presence_sub().await;
        self.emit("contacts", json!({}));
        self.emit("chats", json!({}));
        Ok(json!({}))
    }

    pub fn contact_safety(&self, login: &str) -> Result<Value> {
        let c = self.contacts.get(login).ok_or_else(|| Error::Invalid("нет такого контакта".into()))?;
        let a = self.acct()?;
        let code = safety_code(&a.login, &a.account.public_b64(), login, &c.trust.account_key)?;
        Ok(json!({"code": code, "formatted": format_code(&code), "verified": c.trust.verified}))
    }

    pub fn contact_verify(&mut self, login: &str, key: Option<&str>) -> Result<Value> {
        let c = self.contacts.get_mut(login).ok_or_else(|| Error::Invalid("нет такого контакта".into()))?;
        c.trust.mark_verified(key)?;
        let (t, u, n) = (c.trust.clone(), c.user_id.clone(), c.name.clone());
        self.db().contact_save(&t, &u, &n, now_ms())?;
        self.emit("contacts", json!({}));
        Ok(json!({}))
    }

    pub async fn contact_accept_key(&mut self, login: &str) -> Result<Value> {
        let c = self.contacts.get_mut(login).ok_or_else(|| Error::Invalid("нет такого контакта".into()))?;
        let old: Vec<String> = c.trust.devices.iter().map(|d| d.id.clone()).collect();
        c.trust.accept_key_change()?;
        let (t, u, n) = (c.trust.clone(), c.user_id.clone(), c.name.clone());
        self.db().contact_save(&t, &u, &n, now_ms())?;
        for d in old {
            if t.device(&d).is_none() {
                self.forget_device(&d).await;
            }
        }
        self.emit("contacts", json!({}));
        Ok(json!({}))
    }

    /// Обновить доверие к контакту по серверу.
    pub async fn refresh_contact(&mut self, login: &str) -> Result<()> {
        let user_id = self.contacts.get(login).map(|c| c.user_id.clone()).unwrap_or_default();
        let ws = self.ws()?.clone();
        let u = if user_id.is_empty() { ws.user_by_login(login).await? } else { ws.user_by_id(&user_id).await? };
        let (k, l, s) = user_fields(&u);
        let Some(c) = self.contacts.get_mut(login) else { return Ok(()) };
        if c.user_id.is_empty() {
            c.user_id = u["id"].as_str().unwrap_or_default().to_owned();
        }
        let ev = c.trust.update(k, l, s);
        let (t, uid, n) = (c.trust.clone(), c.user_id.clone(), c.name.clone());
        self.by_user.insert(uid.clone(), login.to_owned());
        match ev {
            TrustEvent::NoChange => {}
            TrustEvent::DevicesChanged { removed, added } => {
                self.db().contact_save(&t, &uid, &n, now_ms())?;
                for d in removed {
                    self.forget_device(&d).await;
                }
                // Новым устройствам — всё, что ещё не доставлено этому собеседнику.
                for d in added {
                    self.requeue_for_device(login, &d)?;
                }
                self.emit("contacts", json!({}));
            }
            TrustEvent::AccountKeyChanged => {
                self.db().contact_save(&t, &uid, &n, now_ms())?;
                self.emit("security", json!({"login": login, "event": "key_changed"}));
                self.emit("contacts", json!({}));
            }
            other => {
                tracing_log(&format!("{login}: {other:?}"));
                self.emit("security", json!({"login": login, "event": format!("{other:?}")}));
            }
        }
        Ok(())
    }

    pub fn my_link(&self) -> Result<Value> {
        let a = self.acct()?;
        let url = ContactLink {
            server: a.server_addr.clone(),
            login: a.login.clone(),
            account_key: a.account.public_b64(),
            fp: a.fp.clone(),
        }
        .to_url()?;
        Ok(json!({"url": url, "login": a.login}))
    }

    pub async fn on_presence(&mut self, user: &str, devs: Vec<String>) -> Result<()> {
        let was: Vec<String> = self.online.get(user).cloned().unwrap_or_default();
        self.online.insert(user.to_owned(), devs.clone());
        // Устройство переподключилось к серверу — неустановленные соединения с ним начинаем заново.
        for d in &devs {
            self.peer_reappeared(d).await;
        }
        for d in was.iter().filter(|d| !devs.contains(d)) {
            self.peer_offline(d).await;
        }
        if let Some(login) = self.by_user.get(user) {
            self.emit("presence", json!({"login": login, "online": !devs.is_empty()}));
        } else if user == self.acct()?.user_id {
            self.emit("devices", json!({}));
            // Своё устройство пришло или ушло — «скачается, когда … будет в сети» в Избранном.
            for d in devs.iter().chain(was.iter()) {
                self.saved_touch(d);
            }
        }
        Ok(())
    }

    // ---------- свои устройства ----------

    pub async fn devices_list(&mut self) -> Result<Value> {
        let v = self.ws()?.request("devices.list", json!({})).await?;
        let own = &self.acct()?.own;
        let me = self.acct()?.dev.id.clone();
        let mut out = vec![];
        for d in v["devices"].as_array().into_iter().flatten() {
            let id = d["id"].as_str().unwrap_or_default();
            out.push(json!({
                "id": id, "name": d["name"], "platform": d["platform"], "created_at": d["created_at"],
                "last_seen": d["last_seen"], "online": d["online"], "current": id == me,
                "trusted": own.device(id).is_some(),
            }));
        }
        Ok(json!(out))
    }

    /// Отозвать своё устройство: новый подписанный список без него.
    pub async fn device_revoke(&mut self, id: &str) -> Result<Value> {
        let a = self.acct()?;
        if id == a.dev.id {
            return Err(Error::Invalid("нельзя отозвать это устройство — выйдите из аккаунта".into()));
        }
        let devices: Vec<_> = a.own.devices.iter().filter(|d| d.id != id).cloned().collect();
        if devices.len() == a.own.devices.len() {
            return Err(Error::Invalid("нет такого устройства".into()));
        }
        let list = DeviceList::new(&a.login, a.own.list_version + 1, devices).sign(&a.account);
        let (l, s) = list.to_wire();
        self.ws()?.request("devices.set_list", json!({"list": l, "sig": s})).await?;
        self.refresh_own().await?;
        self.forget_device(id).await;
        self.emit("devices", json!({}));
        Ok(json!({}))
    }

    // ---------- общее состояние аккаунта ----------

    /// Общее состояние аккаунта: контакты с отметками проверки и автоочистка.
    pub fn account_state(&self) -> AccountState {
        AccountState {
            contacts: self
                .contacts
                .values()
                .map(|c| StateContact {
                    login: c.trust.login.clone(),
                    account_key: c.trust.account_key.clone(),
                    verified: c.trust.verified,
                    name: c.name.clone(),
                })
                .collect(),
            cleanup: self.settings.cleanup,
            updated: now_ms(),
        }
    }

    /// Отправить контакты и автоочистку на сервер (зашифровано ключом аккаунта).
    pub async fn state_push(&mut self) {
        if let Err(e) = self.state_push_inner().await {
            tracing_log(&format!("состояние аккаунта: {e}"));
        }
    }

    async fn state_push_inner(&mut self) -> Result<()> {
        let Ok(ws) = self.ws() else { return Ok(()) };
        let ws = ws.clone();
        for _ in 0..3 {
            let base: i64 =
                self.store.kv_get("state_version")?.and_then(|v| String::from_utf8(v).ok()?.parse().ok()).unwrap_or(0);
            let blob = self.account_state().seal(&self.acct()?.account)?;
            match ws.request("state.put", json!({"base_version": base, "blob": blob})).await {
                Ok(v) => {
                    let ver = v["version"].as_i64().unwrap_or(base + 1);
                    self.store.kv_put("state_version", ver.to_string().as_bytes())?;
                    return Ok(());
                }
                Err(Error::Api { code, .. }) if code == "conflict" => {
                    // Другое своё устройство успело раньше — объединяем и пробуем снова.
                    self.state_pull_inner(false).await?;
                }
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }

    /// Забрать состояние с сервера и объединить с локальным (контакты — объединение).
    pub async fn state_pull(&mut self) {
        if let Err(e) = self.state_pull_inner(true).await {
            tracing_log(&format!("состояние аккаунта: {e}"));
        }
    }

    async fn state_pull_inner(&mut self, push_if_newer: bool) -> Result<()> {
        let ws = self.ws()?.clone();
        let v = ws.request("state.get", json!({})).await?;
        let ver = v["version"].as_i64().unwrap_or(0);
        let blob = v["blob"].as_str().unwrap_or_default();
        let have: i64 =
            self.store.kv_get("state_version")?.and_then(|v| String::from_utf8(v).ok()?.parse().ok()).unwrap_or(0);
        if blob.is_empty() {
            if push_if_newer && !self.contacts.is_empty() {
                Box::pin(self.state_push()).await;
            }
            return Ok(());
        }
        let st = AccountState::open(blob, &self.acct()?.account)?;
        self.store.kv_put("state_version", ver.to_string().as_bytes())?;
        let mut any = false;
        if st.cleanup != self.settings.cleanup && ver > have {
            self.settings.cleanup = st.cleanup;
            self.save_settings()?;
            self.last_cleanup = None;
        }
        let mut local_extra = false;
        for c in &st.contacts {
            let mut changed = false;
            match self.contacts.get_mut(&c.login) {
                Some(local) => {
                    if c.verified && !local.trust.verified && c.account_key == local.trust.account_key {
                        local.trust.verified = true;
                        changed = true;
                    }
                    if local.name.is_empty() && !c.name.is_empty() {
                        local.name = c.name.clone();
                        changed = true;
                    }
                    if changed {
                        any = true;
                        let (t, u, n) = (local.trust.clone(), local.user_id.clone(), local.name.clone());
                        self.db().contact_save(&t, &u, &n, now_ms())?;
                    }
                }
                None => match ws.user_by_login(&c.login).await {
                    Ok(u) => {
                        let expected = Some(c.account_key.as_str());
                        match self.contact_from_user(&u, expected, &c.name).await {
                            Ok(_) => {
                                if c.verified {
                                    let _ = self.contact_verify(&c.login, None);
                                }
                                any = true;
                            }
                            Err(e) => tracing_log(&format!("контакт {} из состояния: {e}", c.login)),
                        }
                    }
                    Err(e) => tracing_log(&format!("контакт {} из состояния: {e}", c.login)),
                },
            }
        }
        for login in self.contacts.keys() {
            if !st.contacts.iter().any(|c| &c.login == login) {
                local_extra = true;
            }
        }
        if any {
            self.emit("contacts", json!({}));
        }
        if local_extra && push_if_newer {
            Box::pin(self.state_push()).await;
        }
        Ok(())
    }
}
