//! Профиль тестового клиента: зашифрованная база ядра, ключи устройства и аккаунта, сессии Olm.

use std::path::Path;

use netlyro_core::account::AccountKey;
use netlyro_core::device::DeviceIdentity;
use netlyro_core::keystore::{KeyProtector, PassphraseFile, load_or_create};
use netlyro_core::sessions::SessionStore;
use netlyro_core::store::Store;
use netlyro_core::util::random_bytes;
use netlyro_core::{Error, Result};
use zeroize::Zeroizing;

pub struct Profile {
    pub store: Store,
    pub dev: DeviceIdentity,
    pub sessions: SessionStore,
    pub account: AccountKey,
    pub login: String,
    pub user_id: String,
    pickle_key: Zeroizing<[u8; 32]>,
}

fn kv_string(store: &Store, k: &str) -> Result<String> {
    let v = store.kv_get(k)?.ok_or_else(|| Error::Invalid(format!("в профиле нет «{k}»")))?;
    String::from_utf8(v).map_err(|_| Error::Invalid(k.into()))
}

impl Profile {
    fn open_store(dir: &Path, password: &str) -> Result<Store> {
        std::fs::create_dir_all(dir)?;
        let protector = PassphraseFile::new(dir.join("db.key"), password);
        let key = load_or_create(&protector as &dyn KeyProtector)?;
        Store::open(&dir.join("netlyro.db"), &key)
    }

    /// Новый профиль: ключ аккаунта и устройство.
    pub fn create(dir: &Path, password: &str, login: &str) -> Result<Self> {
        if dir.join("netlyro.db").exists() {
            return Err(Error::Invalid(format!("профиль уже есть: {}", dir.display())));
        }
        let store = Self::open_store(dir, password)?;
        let pickle_key = Zeroizing::new(random_bytes::<32>());
        store.kv_put("pickle_key", pickle_key.as_slice())?;
        let account = AccountKey::generate();
        store.kv_put("account_key", account.to_bytes().as_slice())?;
        store.kv_put("login", login.as_bytes())?;
        let p = Self {
            store,
            dev: DeviceIdentity::generate(),
            sessions: SessionStore::new(),
            account,
            login: login.to_owned(),
            user_id: String::new(),
            pickle_key,
        };
        p.save_device()?;
        Ok(p)
    }

    /// Открыть существующий профиль.
    pub fn open(dir: &Path, password: &str) -> Result<Self> {
        let store = Self::open_store(dir, password)?;
        let mut pickle_key = Zeroizing::new([0u8; 32]);
        pickle_key.copy_from_slice(&store.kv_get("pickle_key")?.ok_or(Error::DbKey)?);
        let mut acc = Zeroizing::new([0u8; 32]);
        acc.copy_from_slice(&store.kv_get("account_key")?.ok_or(Error::DbKey)?);
        let dev = DeviceIdentity::unpickle(&kv_string(&store, "device")?, &pickle_key)?;
        let sessions = SessionStore::unpickle(&store.load_sessions()?, &pickle_key)?;
        Ok(Self {
            login: kv_string(&store, "login")?,
            user_id: kv_string(&store, "user_id").unwrap_or_default(),
            store,
            dev,
            sessions,
            account: AccountKey::from_bytes(&acc),
            pickle_key,
        })
    }

    pub fn save_device(&self) -> Result<()> {
        self.store.kv_put("device", self.dev.pickle(&self.pickle_key).as_bytes())
    }

    /// Сохранить устройство и сессии Olm (после каждой операции Olm — иначе после сбоя
    /// состояние храповика разойдётся с собеседником).
    pub fn save_olm(&mut self) -> Result<()> {
        self.save_device()?;
        let rows = self.sessions.pickle(&self.pickle_key);
        self.store.save_sessions(&rows)
    }

    pub fn set_user_id(&mut self, id: &str) -> Result<()> {
        self.user_id = id.to_owned();
        self.store.kv_put("user_id", id.as_bytes())
    }
}
