//! Клиент сервера без сети: отпечаток сертификата, адреса, разбор ответов HTTP.

use netlyro_core::client::{Server, backoff, spki_fingerprint};

// Сертификаты, созданные openssl; отпечатки посчитаны им же:
// openssl x509 -pubkey -noout | openssl pkey -pubin -outform DER | openssl dgst -sha256 -binary | base64url
const EC_CERT: &str = "MIIBgzCCASmgAwIBAgIUPv3yXlZTlUg7H2iaPTFZ7vvxTTowCgYIKoZIzj0EAwIwFzEVMBMGA1UEAwwMbmV0bHlyby10ZXN0MB4XDTI2MTIwMjA1NTUwOFoXDTM2MTEyOTA1NTUwOFowFzEVMBMGA1UEAwwMbmV0bHlyby10ZXN0MFkwEwYHKoZIzj0CAQYIKoZIzj0DAQcDQgAElfu/et4gqPx+U4DBfgT/iR1dkt40+owEn4FPbEHs94SBruhnmbsFvf02t0qEIlegvgEly0ZN5kVqLCpzp5kqGaNTMFEwHQYDVR0OBBYEFKs8yzHMXsv5oBfXgEwnpnB8sDGyMB8GA1UdIwQYMBaAFKs8yzHMXsv5oBfXgEwnpnB8sDGyMA8GA1UdEwEB/wQFMAMBAf8wCgYIKoZIzj0EAwIDSAAwRQIgdBvPtt4n0lwYEzLKwoiEfZfBxS3hDu4m2kh+vVZ73JMCIQDny52BYQHGuskjDvATahqBi8xsGZdEbxZAKecxUnkwVQ==";
const EC_FP: &str = "lqP9F-DO5brwdQQ1s5ydAH7JEitT9arwl5AMg7UE3no";
const RSA_CERT: &str = "MIIDBzCCAe+gAwIBAgIUM6KxSF9SnaBh3q15emhua3sp/BowDQYJKoZIhvcNAQELBQAwEzERMA8GA1UEAwwIcnNhLXRlc3QwHhcNMjYxMjAyMDU1NTA4WhcNMzYxMTI5MDU1NTA4WjATMREwDwYDVQQDDAhyc2EtdGVzdDCCASIwDQYJKoZIhvcNAQEBBQADggEPADCCAQoCggEBAMBDbMrGBFz0bC6gbDHXihqvynsQ9JPMM3vJrS9RkCQK+KIpe0+FBbBcdLCpIFzaaxsBa6XH0DhIhBiQ1SPRDEoywBw9YJZk0Lk9BT7brJ+qsW/eKDBkBmTX8wL/NyATAEqNhEpWg5zYse5ceEkYg+h5emvwit+5vbHTZRoak6H2YFj7/57oN+agiXU80f8uvJZCpo36dzgqZlsPd+w7IXs1KlFcrJrjSdMz1u7e5360hvMLvCIWi7HNCaZU5WmMfXTfS4/O2VN13H87jFVKxslMnOTzkEWZzFl8Nsl0+ivA4SD1xosZJzqx0kkHJh0FDeyjhP5TDhDtYMH53jcp3k0CAwEAAaNTMFEwHQYDVR0OBBYEFK8zHQkfS2uU5b7j7SuICAvMFDsuMB8GA1UdIwQYMBaAFK8zHQkfS2uU5b7j7SuICAvMFDsuMA8GA1UdEwEB/wQFMAMBAf8wDQYJKoZIhvcNAQELBQADggEBAIFdKUW8QiLZWjiPdRUVAQCVCfEbHf7orIu1Jy/jA4l7GCALWt1dEDtboBOLxPcloa4QlplV8AH8pMjLpwgwnlFQV79SgKczbOK6af5pW4ihFEgtyCKLhNJB8EhLCwjaPyRB4dvSCyxtCNaf1YOjUGp4G7pY5ja65PdenQ5PPq09wTk7MxpRVY4m3XrRkJuR0iYc6byzcOpupf8ZExnyVSXKAbAMc8KJd37qL9PyFxDDy5oroYsN6oVJ4p+ZfqbW/0c++z1g208fDh87Hnm6pOZ0yRVsHlu1aN17bNeUQH8jT0hVuabsTqO8eJmeuIF1jPrscrEPc2gCi8WaxcCsSII=";
const RSA_FP: &str = "WiV0GpY05jNr1CkdLYXDzLEQIT9mRVmK4O_DQ5JVmrQ";

#[test]
fn отпечаток_как_у_openssl_и_сервера() {
    let ec = netlyro_core::util::b64_decode(EC_CERT).unwrap();
    assert_eq!(spki_fingerprint(&ec).as_deref(), Some(EC_FP));
    let rsa = netlyro_core::util::b64_decode(RSA_CERT).unwrap();
    assert_eq!(spki_fingerprint(&rsa).as_deref(), Some(RSA_FP));
    assert!(spki_fingerprint(&ec[..100]).is_none(), "обрезанный сертификат");
    assert!(spki_fingerprint(b"\x30\x03\x02\x01\x01").is_none());
    assert!(spki_fingerprint(&[]).is_none());
}

#[test]
fn адреса_сервера() {
    for (a, want) in [
        ("chat.example.ru", "chat.example.ru:443"),
        ("chat.example.ru:8443", "chat.example.ru:8443"),
        ("https://chat.example.ru:8443/", "chat.example.ru:8443"),
        ("127.0.0.1:8443", "127.0.0.1:8443"),
        ("[::1]:8443", "[::1]:8443"),
    ] {
        assert_eq!(Server::new(a, None).unwrap().addr(), want, "{a}");
    }
    assert!(Server::new("", None).is_err());
    assert!(Server::new("host:порт", None).is_err());
    assert!(Server::new("host", Some("не-отпечаток")).is_err());
    assert!(Server::new("host", Some(EC_FP)).is_ok());
}

#[test]
fn паузы_переподключения() {
    let first = backoff(0).as_millis();
    assert!((800..=1200).contains(&first), "{first}");
    let late = backoff(20).as_millis();
    assert!((48_000..=72_000).contains(&late), "{late}");
}

#[tokio::test]
async fn нет_сервера_понятная_ошибка() {
    // Порт без сервера: ошибка сети, а не зависание.
    let s = Server::new("127.0.0.1:9", None).unwrap();
    let r = s.info().await;
    assert!(matches!(r, Err(netlyro_core::Error::Net(_))), "{r:?}");
}
