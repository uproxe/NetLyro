//! Хранилища ключа базы.

use netlyro_core::Error;
use netlyro_core::keystore::{KdfParams, KeyProtector, PassphraseFile, load_or_create};

fn fast() -> KdfParams {
    KdfParams { m_kib: 8 * 1024, t: 1, p: 1 }
}

#[test]
fn пароль_argon2id() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("db.key");
    let p = PassphraseFile::with_params(path.clone(), "очень-длинный пароль", fast());
    assert!(p.load().unwrap().is_none());
    let key = load_or_create(&p).unwrap();
    assert_eq!(*p.load().unwrap().unwrap(), *key);

    // Другой пароль — ключ не расшифровать.
    let wrong = PassphraseFile::with_params(path.clone(), "другой пароль!!", fast());
    assert!(matches!(wrong.load(), Err(Error::DbKey)));

    // Повреждённый файл.
    let mut raw = std::fs::read(&path).unwrap();
    let last = raw.len() - 1;
    raw[last] ^= 1;
    std::fs::write(&path, &raw).unwrap();
    assert!(p.load().is_err());
    std::fs::write(&path, b"garbage").unwrap();
    assert!(matches!(p.load(), Err(Error::Keystore(_))));

    p.delete().unwrap();
    assert!(p.load().unwrap().is_none());
    assert!(PassphraseFile::new(path, "short").store(&[0u8; 32]).is_err(), "пароль короче 8 символов");
}

#[test]
fn параметры_по_умолчанию() {
    let d = KdfParams::default();
    assert_eq!((d.m_kib, d.t, d.p), (64 * 1024, 3, 1));
}

#[cfg(windows)]
#[test]
fn dpapi_windows() {
    use netlyro_core::keystore::windows::{Dpapi, protect, unprotect};
    let blob = protect(b"secret-bytes").unwrap();
    assert!(!blob.windows(12).any(|w| w == b"secret-bytes"));
    assert_eq!(unprotect(&blob).unwrap().as_slice(), b"secret-bytes");
    let mut bad = blob.clone();
    let mid = bad.len() / 2;
    bad[mid] ^= 1;
    assert!(unprotect(&bad).is_err());

    let dir = tempfile::tempdir().unwrap();
    let p = Dpapi::new(dir.path().join("k.dpapi"));
    let key = load_or_create(&p).unwrap();
    assert_eq!(*p.load().unwrap().unwrap(), *key);
    p.delete().unwrap();
    assert!(p.load().unwrap().is_none());
}

/// Связка ключей macOS. В CI включается переменной NETLYRO_TEST_KEYCHAIN=1.
#[cfg(target_os = "macos")]
#[test]
fn keychain_macos() {
    if std::env::var("NETLYRO_TEST_KEYCHAIN").as_deref() != Ok("1") {
        eprintln!("пропущено: NETLYRO_TEST_KEYCHAIN не задана");
        return;
    }
    use netlyro_core::keystore::macos::Keychain;
    let p = Keychain::new(&format!("test-{}", netlyro_core::util::random_id(6)));
    let key = load_or_create(&p).unwrap();
    assert_eq!(*p.load().unwrap().unwrap(), *key);
    p.delete().unwrap();
    assert!(p.load().unwrap().is_none());
}

/// Secret Service. В CI запускается внутри dbus-run-session с gnome-keyring
/// и переменной NETLYRO_TEST_SECRET_SERVICE=1.
#[cfg(target_os = "linux")]
#[test]
fn secret_service_linux() {
    if std::env::var("NETLYRO_TEST_SECRET_SERVICE").as_deref() != Ok("1") {
        eprintln!("пропущено: NETLYRO_TEST_SECRET_SERVICE не задана");
        return;
    }
    use netlyro_core::keystore::linux::SecretService;
    assert!(SecretService::available());
    let p = SecretService::new(&format!("test-{}", netlyro_core::util::random_id(6)));
    let key = load_or_create(&p).unwrap();
    assert_eq!(*p.load().unwrap().unwrap(), *key);
    p.delete().unwrap();
    assert!(p.load().unwrap().is_none());
}
