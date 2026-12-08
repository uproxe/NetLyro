//! Аватарки. Сервер их не видит и не хранит.
//!
//! Своя аватарка (JPEG или PNG до [`MAX_AVATAR`] байт — приложение уменьшает фото до 256×256) лежит в
//! зашифрованной базе и уходит на свои устройства событием журнала `av`. Собеседникам — напрямую:
//! при каждом соединении (и сразу после смены — через очередь) им приходит `profile.hash` с отпечатком
//! и временем смены; если у них другая и не новее — они просят `profile.get`, а получают `profile` с
//! самой картинкой. Аватарка собеседника хранится у каждого своего устройства отдельно — каждое
//! получает её от него само.

use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::Core;
use super::db::JEvent;
use crate::util::{b64, b64_decode, now_ms};
use crate::{Error, Result};

/// Предел картинки: вместе с base64 и заголовками она должна поместиться в один конверт (64 КБ).
pub const MAX_AVATAR: usize = 40_000;

const ME: &str = "@me";

/// Отпечаток картинки для сравнения; пустой — аватарки нет.
fn avatar_hash(data: &[u8]) -> String {
    if data.is_empty() {
        return String::new();
    }
    b64(Sha256::digest(data))[..22].to_owned()
}

/// Картинка похожа на JPEG или PNG и не больше предела.
fn avatar_ok(data: &[u8]) -> bool {
    data.len() <= MAX_AVATAR
        && (data.starts_with(&[0xFF, 0xD8, 0xFF])
            || data.starts_with(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]))
}

impl Core {
    fn avatar_get(&self, who: &str) -> (Vec<u8>, i64) {
        let data = self.store.kv_get(&format!("avatar:{who}")).ok().flatten().unwrap_or_default();
        let at = self
            .store
            .kv_get(&format!("avatar_at:{who}"))
            .ok()
            .flatten()
            .and_then(|v| String::from_utf8(v).ok()?.parse().ok())
            .unwrap_or(0);
        (data, at)
    }

    fn avatar_put(&self, who: &str, data: &[u8], at: i64) -> Result<()> {
        if data.is_empty() {
            self.store.kv_delete(&format!("avatar:{who}"))?;
        } else {
            self.store.kv_put(&format!("avatar:{who}"), data)?;
        }
        self.store.kv_put(&format!("avatar_at:{who}"), at.to_string().as_bytes())
    }

    /// Отпечаток аватарки: своей (`login` — свой логин) или собеседника; пустой — нет.
    pub(crate) fn avatar_id(&self, login: &str) -> String {
        let who = if self.acct.as_ref().is_some_and(|a| a.login == login) { ME } else { login };
        avatar_hash(&self.avatar_get(who).0)
    }

    /// `avatars.get`: картинка (base64) своя или собеседника.
    pub(crate) fn avatar_json(&self, login: &str) -> Result<Value> {
        let who = if self.acct()?.login == login || login.is_empty() { ME } else { login };
        let (data, at) = self.avatar_get(who);
        Ok(json!({"login": login, "id": avatar_hash(&data), "data": b64(&data), "at": at}))
    }

    /// Поставить или убрать (пустые данные) свою аватарку.
    pub(crate) async fn avatar_set(&mut self, data_b64: &str) -> Result<Value> {
        let data = if data_b64.is_empty() { vec![] } else { b64_decode(data_b64)? };
        if !data.is_empty() && !avatar_ok(&data) {
            return Err(Error::Invalid(format!("нужна картинка JPEG или PNG до {} КБ", MAX_AVATAR / 1000)));
        }
        let at = now_ms().max(self.avatar_get(ME).1 + 1);
        self.avatar_put(ME, &data, at)?;
        // Свои устройства — журналом (прежние такие события больше не нужны).
        self.journal_sync("av", "avatar", json!({"data": b64(&data), "at": at}))?;
        // Только что записанное событие остаётся. (Раньше здесь была отсечка по времени «сейчас − 1 мс»: если
        // запись в базу шла дольше, новое событие удалялось тоже, и аватарка не доходила до своих устройств.)
        let source = self.acct()?.dev.id.clone();
        self.db().journal_prune_kind_except("av", &source, self.sync.my_seq)?;
        self.avatar_announce().await?;
        let login = self.acct()?.login.clone();
        self.emit("avatar", json!({"login": login, "id": avatar_hash(&data)}));
        Ok(json!({"id": avatar_hash(&data)}))
    }

    /// Собеседникам — что аватарка сменилась (через очередь: дойдёт, когда их устройство будет в сети).
    async fn avatar_announce(&mut self) -> Result<()> {
        let (data, at) = self.avatar_get(ME);
        let h = avatar_hash(&data);
        let targets: Vec<(String, String)> = self
            .contacts
            .values()
            .filter(|c| c.trust.sending_allowed())
            .flat_map(|c| c.trust.devices.iter().map(|d| (d.id.clone(), c.trust.login.clone())))
            .collect();
        for (dev, login) in targets {
            self.send_reliable(&dev, &login, "profile.hash", json!({"h": h, "at": at}), "").await?;
        }
        Ok(())
    }

    /// Соединение с устройством собеседника открыто — сообщить отпечаток своей аватарки.
    pub(crate) async fn avatar_hello(&mut self, dev: &str) -> Result<()> {
        let (data, at) = self.avatar_get(ME);
        if at == 0 {
            return Ok(());
        }
        self.send_dc(dev, "profile.hash", json!({"h": avatar_hash(&data), "at": at})).await
    }

    /// `av` из журнала своего устройства: новее нашей — взять.
    pub(crate) fn avatar_applied(&mut self, e: &JEvent) -> Result<bool> {
        let at = e.body["at"].as_i64().unwrap_or(0);
        if at <= self.avatar_get(ME).1 {
            return Ok(false);
        }
        let data = b64_decode(e.body["data"].as_str().unwrap_or_default())?;
        if !data.is_empty() && !avatar_ok(&data) {
            return Err(Error::Invalid("аватарка не JPEG/PNG или слишком большая".into()));
        }
        self.avatar_put(ME, &data, at)?;
        self.db().journal_prune_kind("av", e.at)?;
        let login = self.acct()?.login.clone();
        self.emit("avatar", json!({"login": login, "id": avatar_hash(&data)}));
        Ok(true)
    }

    /// `profile.hash`, `profile.get`, `profile` от устройства собеседника.
    pub(crate) async fn recv_profile(&mut self, dev: &str, owner: &str, kind: &str, b: &Value) -> Result<()> {
        if !self.contacts.contains_key(owner) {
            return Ok(());
        }
        match kind {
            "profile.hash" => {
                let (h, at) = (b["h"].as_str().unwrap_or_default(), b["at"].as_i64().unwrap_or(0));
                let (cur, cur_at) = self.avatar_get(owner);
                if at <= cur_at || h == avatar_hash(&cur) {
                    return Ok(());
                }
                if h.is_empty() {
                    self.avatar_put(owner, &[], at)?;
                    self.emit("avatar", json!({"login": owner, "id": ""}));
                    self.emit("contacts", json!({}));
                } else {
                    self.send_dc(dev, "profile.get", json!({})).await?;
                }
            }
            "profile.get" => {
                let (data, at) = self.avatar_get(ME);
                self.send_dc(dev, "profile", json!({"data": b64(&data), "h": avatar_hash(&data), "at": at})).await?;
            }
            "profile" => {
                let at = b["at"].as_i64().unwrap_or(0);
                if at <= self.avatar_get(owner).1 {
                    return Ok(());
                }
                let data = b64_decode(b["data"].as_str().unwrap_or_default())?;
                if !data.is_empty() && !avatar_ok(&data) {
                    return Err(Error::Invalid(format!("аватарка от {owner}: не JPEG/PNG или больше предела")));
                }
                self.avatar_put(owner, &data, at)?;
                self.emit("avatar", json!({"login": owner, "id": avatar_hash(&data)}));
                self.emit("contacts", json!({}));
                self.emit("chats", json!({}));
            }
            _ => {}
        }
        Ok(())
    }

    /// Собеседник удалён — его аватарка тоже.
    pub(crate) fn avatar_forget(&self, login: &str) {
        let _ = self.store.kv_delete(&format!("avatar:{login}"));
        let _ = self.store.kv_delete(&format!("avatar_at:{login}"));
    }
}
