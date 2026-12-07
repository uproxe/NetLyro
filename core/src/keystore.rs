//! Защита ключа локальной базы средствами ОС.
//!
//! - Windows — DPAPI (ключ расшифровывается только под этим пользователем Windows);
//! - macOS и iOS — связка ключей (Keychain);
//! - Linux — Secret Service (GNOME Keyring, KWallet); если его нет — пароль при запуске + Argon2id;
//! - Android — неизвлекаемый ключ Android Keystore (обёртка на стороне Kotlin), сюда приходит готовый ключ.

use std::path::{Path, PathBuf};

use aes_gcm::Aes256Gcm;
use aes_gcm::aead::{Aead, KeyInit, Nonce, Payload};
use zeroize::Zeroizing;

use crate::util::random_bytes;
use crate::{Error, Result};

/// Хранилище ключа базы.
pub trait KeyProtector {
    /// Название для настроек и журнала.
    fn name(&self) -> &'static str;
    /// Сохранить ключ (заменяет прежний).
    fn store(&self, key: &[u8; 32]) -> Result<()>;
    /// Прочитать ключ; `None` — ключа ещё нет.
    fn load(&self) -> Result<Option<Zeroizing<[u8; 32]>>>;
    /// Удалить ключ (выход из аккаунта, сброс).
    fn delete(&self) -> Result<()>;
}

/// Прочитать ключ или создать новый случайный.
pub fn load_or_create(p: &dyn KeyProtector) -> Result<Zeroizing<[u8; 32]>> {
    if let Some(k) = p.load()? {
        return Ok(k);
    }
    let key = Zeroizing::new(random_bytes::<32>());
    p.store(&key)?;
    // Проверяем, что ключ действительно читается обратно.
    match p.load()? {
        Some(k) if *k == *key => Ok(key),
        _ => Err(Error::Keystore(format!("{}: ключ не читается после записи", p.name()))),
    }
}

/// Хранилище по умолчанию для этой ОС. `profile` различает профили (несколько аккаунтов);
/// `dir` — каталог данных приложения.
pub fn platform_default(dir: &Path, profile: &str) -> Option<Box<dyn KeyProtector>> {
    #[cfg(windows)]
    {
        let _ = profile;
        Some(Box::new(windows::Dpapi::new(dir.join(format!("{profile}.key.dpapi")))))
    }
    #[cfg(any(target_os = "macos", target_os = "ios"))]
    {
        let _ = dir;
        Some(Box::new(macos::Keychain::new(profile)))
    }
    #[cfg(target_os = "linux")]
    {
        let _ = dir;
        linux::SecretService::available().then(|| Box::new(linux::SecretService::new(profile)) as Box<dyn KeyProtector>)
    }
    #[cfg(not(any(windows, target_os = "macos", target_os = "ios", target_os = "linux")))]
    {
        let _ = (dir, profile);
        None
    }
}

// ---------- пароль + Argon2id (запасной вариант на любой ОС) ----------

const PASS_MAGIC: &[u8; 4] = b"NLK1";
const PASS_AAD: &[u8] = b"netlyro-db-key-passphrase-v1";

/// Параметры Argon2id для пароля на клиенте.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KdfParams {
    pub m_kib: u32,
    pub t: u32,
    pub p: u32,
}

impl Default for KdfParams {
    /// 64 МиБ, 3 прохода — несколько сотен миллисекунд на обычном компьютере.
    fn default() -> Self {
        Self { m_kib: 64 * 1024, t: 3, p: 1 }
    }
}

/// Ключ базы, зашифрованный ключом из пароля (Argon2id + AES-256-GCM), в файле.
pub struct PassphraseFile {
    path: PathBuf,
    passphrase: Zeroizing<String>,
    params: KdfParams,
}

impl PassphraseFile {
    pub fn new(path: PathBuf, passphrase: &str) -> Self {
        Self::with_params(path, passphrase, KdfParams::default())
    }

    pub fn with_params(path: PathBuf, passphrase: &str, params: KdfParams) -> Self {
        Self { path, passphrase: Zeroizing::new(passphrase.to_owned()), params }
    }

    fn derive(&self, salt: &[u8], params: KdfParams) -> Result<Zeroizing<[u8; 32]>> {
        use argon2::{Algorithm, Argon2, Params, Version};
        let p = Params::new(params.m_kib, params.t, params.p, Some(32)).map_err(|e| Error::Keystore(e.to_string()))?;
        let mut out = Zeroizing::new([0u8; 32]);
        Argon2::new(Algorithm::Argon2id, Version::V0x13, p)
            .hash_password_into(self.passphrase.as_bytes(), salt, out.as_mut_slice())
            .map_err(|e| Error::Keystore(e.to_string()))?;
        Ok(out)
    }
}

impl KeyProtector for PassphraseFile {
    fn name(&self) -> &'static str {
        "пароль"
    }

    fn store(&self, key: &[u8; 32]) -> Result<()> {
        if self.passphrase.chars().count() < 8 {
            return Err(Error::Invalid("пароль короче 8 символов".into()));
        }
        let salt = random_bytes::<16>();
        let nonce = random_bytes::<12>();
        let kek = self.derive(&salt, self.params)?;
        let aead = Aes256Gcm::new_from_slice(kek.as_slice()).expect("длина ключа 32");
        let ct = aead
            .encrypt(&Nonce::<Aes256Gcm>::from(nonce), Payload { msg: key, aad: PASS_AAD })
            .map_err(|_| Error::Keystore("шифрование ключа".into()))?;
        let mut f = Vec::with_capacity(4 + 12 + 16 + 12 + ct.len());
        f.extend_from_slice(PASS_MAGIC);
        f.extend_from_slice(&self.params.m_kib.to_be_bytes());
        f.extend_from_slice(&self.params.t.to_be_bytes());
        f.extend_from_slice(&self.params.p.to_be_bytes());
        f.extend_from_slice(&salt);
        f.extend_from_slice(&nonce);
        f.extend_from_slice(&ct);
        write_private(&self.path, &f)
    }

    fn load(&self) -> Result<Option<Zeroizing<[u8; 32]>>> {
        let f = match std::fs::read(&self.path) {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        if f.len() != 4 + 12 + 16 + 12 + 32 + 16 || &f[..4] != PASS_MAGIC {
            return Err(Error::Keystore("файл ключа повреждён".into()));
        }
        let rd = |i: usize| u32::from_be_bytes([f[i], f[i + 1], f[i + 2], f[i + 3]]);
        let params = KdfParams { m_kib: rd(4), t: rd(8), p: rd(12) };
        if params.m_kib > 1024 * 1024 || params.t > 20 || params.p > 16 {
            return Err(Error::Keystore("недопустимые параметры в файле ключа".into()));
        }
        let kek = self.derive(&f[16..32], params)?;
        let mut nonce = [0u8; 12];
        nonce.copy_from_slice(&f[32..44]);
        let aead = Aes256Gcm::new_from_slice(kek.as_slice()).expect("длина ключа 32");
        let plain = Zeroizing::new(
            aead.decrypt(&Nonce::<Aes256Gcm>::from(nonce), Payload { msg: &f[44..], aad: PASS_AAD })
                .map_err(|_| Error::DbKey)?,
        );
        let mut key = Zeroizing::new([0u8; 32]);
        key.copy_from_slice(&plain);
        Ok(Some(key))
    }

    fn delete(&self) -> Result<()> {
        remove_if_exists(&self.path)
    }
}

/// Ключ, который передала платформа (Android Keystore на стороне Kotlin) — просто держим его.
pub struct ProvidedKey(pub Zeroizing<[u8; 32]>);

impl KeyProtector for ProvidedKey {
    fn name(&self) -> &'static str {
        "ключ платформы"
    }
    fn store(&self, _key: &[u8; 32]) -> Result<()> {
        Err(Error::Keystore("ключ хранится на стороне платформы".into()))
    }
    fn load(&self) -> Result<Option<Zeroizing<[u8; 32]>>> {
        Ok(Some(self.0.clone()))
    }
    fn delete(&self) -> Result<()> {
        Ok(())
    }
}

fn write_private(path: &Path, data: &[u8]) -> Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension("tmp");
    {
        use std::io::Write;
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut f = opts.open(&tmp)?;
        f.write_all(data)?;
        f.sync_all()?;
    }
    std::fs::rename(&tmp, path)?;
    Ok(())
}

fn remove_if_exists(path: &Path) -> Result<()> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e.into()),
    }
}

// ---------- Windows: DPAPI ----------

#[cfg(windows)]
pub mod windows {
    //! DPAPI: `CryptProtectData` без интерфейса, с дополнительной энтропией приложения.

    use std::ffi::c_void;
    use std::path::PathBuf;

    use zeroize::Zeroizing;

    use super::{KeyProtector, remove_if_exists, write_private};
    use crate::{Error, Result};

    #[repr(C)]
    struct DataBlob {
        cb_data: u32,
        pb_data: *mut u8,
    }

    const CRYPTPROTECT_UI_FORBIDDEN: u32 = 0x1;
    const ENTROPY: &[u8] = b"netlyro-db-key-v1";

    #[link(name = "crypt32")]
    unsafe extern "system" {
        fn CryptProtectData(
            p_data_in: *const DataBlob,
            sz_data_descr: *const u16,
            p_optional_entropy: *const DataBlob,
            pv_reserved: *mut c_void,
            p_prompt_struct: *mut c_void,
            dw_flags: u32,
            p_data_out: *mut DataBlob,
        ) -> i32;
        fn CryptUnprotectData(
            p_data_in: *const DataBlob,
            ppsz_data_descr: *mut *mut u16,
            p_optional_entropy: *const DataBlob,
            pv_reserved: *mut c_void,
            p_prompt_struct: *mut c_void,
            dw_flags: u32,
            p_data_out: *mut DataBlob,
        ) -> i32;
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn LocalFree(h_mem: *mut c_void) -> *mut c_void;
        fn GetLastError() -> u32;
    }

    fn blob(data: &[u8]) -> DataBlob {
        DataBlob { cb_data: data.len() as u32, pb_data: data.as_ptr() as *mut u8 }
    }

    /// Забрать результат DPAPI в Vec, затереть и освободить буфер Windows.
    unsafe fn take(out: &mut DataBlob) -> Zeroizing<Vec<u8>> {
        let len = out.cb_data as usize;
        // SAFETY: Windows вернула буфер длиной cb_data, выделенный LocalAlloc.
        let v = unsafe { std::slice::from_raw_parts(out.pb_data, len) }.to_vec();
        unsafe {
            std::ptr::write_bytes(out.pb_data, 0, len);
            LocalFree(out.pb_data as *mut c_void);
        }
        out.pb_data = std::ptr::null_mut();
        Zeroizing::new(v)
    }

    /// Защитить данные для текущего пользователя Windows.
    pub fn protect(data: &[u8]) -> Result<Vec<u8>> {
        let input = blob(data);
        let entropy = blob(ENTROPY);
        let descr: Vec<u16> = "NetLyro".encode_utf16().chain(std::iter::once(0)).collect();
        let mut out = DataBlob { cb_data: 0, pb_data: std::ptr::null_mut() };
        // SAFETY: все указатели действительны на время вызова.
        let ok = unsafe {
            CryptProtectData(
                &input,
                descr.as_ptr(),
                &entropy,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut out,
            )
        };
        if ok == 0 {
            return Err(Error::Keystore(format!("DPAPI: ошибка {}", unsafe { GetLastError() })));
        }
        Ok(unsafe { take(&mut out) }.to_vec())
    }

    /// Снять защиту DPAPI.
    pub fn unprotect(data: &[u8]) -> Result<Zeroizing<Vec<u8>>> {
        let input = blob(data);
        let entropy = blob(ENTROPY);
        let mut out = DataBlob { cb_data: 0, pb_data: std::ptr::null_mut() };
        // SAFETY: все указатели действительны на время вызова.
        let ok = unsafe {
            CryptUnprotectData(
                &input,
                std::ptr::null_mut(),
                &entropy,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut out,
            )
        };
        if ok == 0 {
            return Err(Error::Keystore(format!("DPAPI: ошибка {}", unsafe { GetLastError() })));
        }
        Ok(unsafe { take(&mut out) })
    }

    /// Ключ базы в файле, защищённом DPAPI.
    pub struct Dpapi {
        path: PathBuf,
    }

    impl Dpapi {
        pub fn new(path: PathBuf) -> Self {
            Self { path }
        }
    }

    impl KeyProtector for Dpapi {
        fn name(&self) -> &'static str {
            "DPAPI"
        }
        fn store(&self, key: &[u8; 32]) -> Result<()> {
            write_private(&self.path, &protect(key)?)
        }
        fn load(&self) -> Result<Option<Zeroizing<[u8; 32]>>> {
            let data = match std::fs::read(&self.path) {
                Ok(d) => d,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
                Err(e) => return Err(e.into()),
            };
            let plain = unprotect(&data)?;
            let mut key = Zeroizing::new([0u8; 32]);
            if plain.len() != 32 {
                return Err(Error::Keystore("DPAPI: неверная длина ключа".into()));
            }
            key.copy_from_slice(&plain);
            Ok(Some(key))
        }
        fn delete(&self) -> Result<()> {
            remove_if_exists(&self.path)
        }
    }
}

// ---------- macOS и iOS: связка ключей ----------

#[cfg(any(target_os = "macos", target_os = "ios"))]
pub mod macos {
    use security_framework::passwords::{delete_generic_password, get_generic_password, set_generic_password};
    use zeroize::Zeroizing;

    use super::KeyProtector;
    use crate::{Error, Result};

    const SERVICE: &str = "NetLyro";
    const NOT_FOUND: i32 = -25300; // errSecItemNotFound

    pub struct Keychain {
        account: String,
    }

    impl Keychain {
        pub fn new(profile: &str) -> Self {
            Self { account: format!("db-key:{profile}") }
        }
    }

    impl KeyProtector for Keychain {
        fn name(&self) -> &'static str {
            if cfg!(target_os = "ios") { "связка ключей iOS" } else { "связка ключей macOS" }
        }
        fn store(&self, key: &[u8; 32]) -> Result<()> {
            set_generic_password(SERVICE, &self.account, key).map_err(|e| Error::Keystore(format!("Keychain: {e}")))
        }
        fn load(&self) -> Result<Option<Zeroizing<[u8; 32]>>> {
            match get_generic_password(SERVICE, &self.account) {
                Ok(v) => {
                    let v = Zeroizing::new(v);
                    if v.len() != 32 {
                        return Err(Error::Keystore("Keychain: неверная длина ключа".into()));
                    }
                    let mut key = Zeroizing::new([0u8; 32]);
                    key.copy_from_slice(&v);
                    Ok(Some(key))
                }
                Err(e) if e.code() == NOT_FOUND => Ok(None),
                Err(e) => Err(Error::Keystore(format!("Keychain: {e}"))),
            }
        }
        fn delete(&self) -> Result<()> {
            match delete_generic_password(SERVICE, &self.account) {
                Ok(()) => Ok(()),
                Err(e) if e.code() == NOT_FOUND => Ok(()),
                Err(e) => Err(Error::Keystore(format!("Keychain: {e}"))),
            }
        }
    }
}

// ---------- Linux: Secret Service ----------

#[cfg(target_os = "linux")]
pub mod linux {
    use std::collections::HashMap;

    use secret_service::EncryptionType;
    use secret_service::blocking::SecretService as Ss;
    use zeroize::Zeroizing;

    use super::KeyProtector;
    use crate::{Error, Result};

    const LABEL: &str = "NetLyro: ключ локальной базы";

    pub struct SecretService {
        profile: String,
    }

    fn err(e: secret_service::Error) -> Error {
        Error::Keystore(format!("Secret Service: {e}"))
    }

    impl SecretService {
        pub fn new(profile: &str) -> Self {
            Self { profile: profile.to_owned() }
        }

        /// Есть ли служба (в сеансе с GNOME Keyring или KWallet).
        pub fn available() -> bool {
            Ss::connect(EncryptionType::Dh).and_then(|s| s.get_default_collection().map(|_| ())).is_ok()
        }

        fn attrs(&self) -> HashMap<&str, &str> {
            HashMap::from([("application", "netlyro"), ("kind", "db-key"), ("profile", self.profile.as_str())])
        }
    }

    impl KeyProtector for SecretService {
        fn name(&self) -> &'static str {
            "Secret Service"
        }
        fn store(&self, key: &[u8; 32]) -> Result<()> {
            let ss = Ss::connect(EncryptionType::Dh).map_err(err)?;
            let col = ss.get_default_collection().map_err(err)?;
            col.ensure_unlocked().map_err(err)?;
            col.create_item(LABEL, self.attrs(), key, true, "application/octet-stream").map_err(err)?;
            Ok(())
        }
        fn load(&self) -> Result<Option<Zeroizing<[u8; 32]>>> {
            let ss = Ss::connect(EncryptionType::Dh).map_err(err)?;
            let found = ss.search_items(self.attrs()).map_err(err)?;
            let item = match (found.unlocked.first(), found.locked.first()) {
                (Some(i), _) => i,
                (None, Some(i)) => {
                    i.unlock().map_err(err)?;
                    i
                }
                (None, None) => return Ok(None),
            };
            let v = Zeroizing::new(item.get_secret().map_err(err)?);
            if v.len() != 32 {
                return Err(Error::Keystore("Secret Service: неверная длина ключа".into()));
            }
            let mut key = Zeroizing::new([0u8; 32]);
            key.copy_from_slice(&v);
            Ok(Some(key))
        }
        fn delete(&self) -> Result<()> {
            let ss = Ss::connect(EncryptionType::Dh).map_err(err)?;
            let found = ss.search_items(self.attrs()).map_err(err)?;
            for i in found.unlocked.iter().chain(found.locked.iter()) {
                i.delete().map_err(err)?;
            }
            Ok(())
        }
    }
}
