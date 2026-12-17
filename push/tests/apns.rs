//! The Apple client against a local fake APNs: plain HTTP/2 (prior
//! knowledge) on 127.0.0.1. The signing key is made fresh for each test,
//! in memory.

use std::collections::VecDeque;
use std::convert::Infallible;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::Engine;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use bytes::Bytes;
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper::service::service_fn;
use hyper::{HeaderMap, Method, Request, Response, StatusCode, Version};
use hyper_util::rt::{TokioExecutor, TokioIo};
use plutos_push::apns::{ApnsConfig, ApnsError, ApnsSender};
use plutos_push::{
    Config, Log, Notification, Outcome, Platform, Sender, Senders, Token, payload, serve,
};
use ring::rand::SystemRandom;
use ring::signature::{
    ECDSA_P256_SHA256_FIXED, ECDSA_P256_SHA256_FIXED_SIGNING, EcdsaKeyPair, KeyPair,
    UnparsedPublicKey,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

const APNS: &str = "a1b2c3d4e5f60718293a4b5c6d7e8f90a1b2c3d4e5f60718293a4b5c6d7e8f90";
const KEY_ID: &str = "ABC123DEFG";
const TEAM_ID: &str = "TEAM123456";

/// A throwaway P-256 key: its `.p8` text and its public key.
fn test_key() -> (String, Vec<u8>) {
    let rng = SystemRandom::new();
    let pkcs8 = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &rng).unwrap();
    let pair =
        EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, pkcs8.as_ref(), &rng).unwrap();
    let b64 = STANDARD.encode(pkcs8.as_ref());
    let lines: Vec<&str> = b64
        .as_bytes()
        .chunks(64)
        .map(|c| std::str::from_utf8(c).unwrap())
        .collect();
    let pem = format!(
        "-----BEGIN PRIVATE KEY-----\n{}\n-----END PRIVATE KEY-----\n",
        lines.join("\n")
    );
    (pem, pair.public_key().as_ref().to_vec())
}

#[derive(Debug, Clone)]
struct Seen {
    version: Version,
    method: Method,
    path: String,
    headers: HeaderMap,
    body: Bytes,
}

/// A fake APNs: records each request and answers from a script (200 with
/// no body once the script runs out).
struct FakeApns {
    addr: SocketAddr,
    seen: Arc<Mutex<Vec<Seen>>>,
    script: Arc<Mutex<VecDeque<(u16, &'static str)>>>,
}

impl FakeApns {
    async fn start() -> FakeApns {
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let script = Arc::new(Mutex::new(VecDeque::new()));
        let (s2, sc2) = (seen.clone(), script.clone());
        tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = l.accept().await else {
                    continue;
                };
                let (seen, script) = (s2.clone(), sc2.clone());
                tokio::spawn(async move {
                    let svc = service_fn(move |req: Request<Incoming>| {
                        let (seen, script) = (seen.clone(), script.clone());
                        async move {
                            let (parts, body) = req.into_parts();
                            let body = body.collect().await.unwrap().to_bytes();
                            seen.lock().unwrap().push(Seen {
                                version: parts.version,
                                method: parts.method,
                                path: parts.uri.path().to_string(),
                                headers: parts.headers,
                                body,
                            });
                            let (status, reason) =
                                script.lock().unwrap().pop_front().unwrap_or((200, ""));
                            let body = if reason.is_empty() {
                                Bytes::new()
                            } else {
                                Bytes::from(format!(r#"{{"reason":"{reason}"}}"#))
                            };
                            let mut r = Response::new(Full::new(body));
                            *r.status_mut() = StatusCode::from_u16(status).unwrap();
                            Ok::<_, Infallible>(r)
                        }
                    });
                    let _ = hyper::server::conn::http2::Builder::new(TokioExecutor::new())
                        .serve_connection(TokioIo::new(stream), svc)
                        .await;
                });
            }
        });
        FakeApns { addr, seen, script }
    }

    fn answer(&self, status: u16, reason: &'static str) {
        self.script.lock().unwrap().push_back((status, reason));
    }

    fn seen(&self) -> Vec<Seen> {
        self.seen.lock().unwrap().clone()
    }

    fn config(&self, pem: &str) -> ApnsConfig {
        ApnsConfig {
            base: format!("http://{}", self.addr),
            ..ApnsConfig::new(pem.to_string(), KEY_ID.to_string(), TEAM_ID.to_string())
        }
    }
}

fn quiet() -> Log {
    Arc::new(|_| {})
}

fn note(token: &str) -> Notification {
    Notification {
        platform: Platform::Apns,
        token: Token::new(Platform::Apns, token).unwrap(),
        expires_at_unix: 1_800_000_000,
        ttl_secs: 600,
    }
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

fn header<'a>(s: &'a Seen, name: &str) -> &'a str {
    s.headers
        .get(name)
        .unwrap_or_else(|| panic!("no {name}"))
        .to_str()
        .unwrap()
}

/// Checks a signing token and returns its `iat`.
fn check_jwt(auth: &str, public: &[u8]) -> u64 {
    let jwt = auth.strip_prefix("bearer ").expect("bearer");
    let parts: Vec<&str> = jwt.split('.').collect();
    assert_eq!(parts.len(), 3);
    let head: serde_json::Value =
        serde_json::from_slice(&URL_SAFE_NO_PAD.decode(parts[0]).unwrap()).unwrap();
    assert_eq!(head, serde_json::json!({"alg": "ES256", "kid": KEY_ID}));
    let claims: serde_json::Value =
        serde_json::from_slice(&URL_SAFE_NO_PAD.decode(parts[1]).unwrap()).unwrap();
    assert_eq!(claims["iss"], TEAM_ID);
    assert_eq!(claims.as_object().unwrap().len(), 2, "only iss and iat");
    let sig = URL_SAFE_NO_PAD.decode(parts[2]).unwrap();
    assert_eq!(sig.len(), 64, "ES256 is r||s, 64 bytes");
    UnparsedPublicKey::new(&ECDSA_P256_SHA256_FIXED, public)
        .verify(format!("{}.{}", parts[0], parts[1]).as_bytes(), &sig)
        .expect("signature");
    claims["iat"].as_u64().unwrap()
}

#[tokio::test]
async fn sends_the_exact_request_over_http2() {
    let fake = FakeApns::start().await;
    let (pem, public) = test_key();
    let apns = ApnsSender::new(fake.config(&pem), quiet()).unwrap();
    let before = unix_now();
    assert_eq!(apns.send(&note(APNS)).await, Outcome::Ok);
    let seen = fake.seen();
    assert_eq!(seen.len(), 1);
    let s = &seen[0];
    assert_eq!(s.version, Version::HTTP_2);
    assert_eq!(s.method, Method::POST);
    assert_eq!(s.path, format!("/3/device/{APNS}"));
    assert_eq!(header(s, "apns-push-type"), "alert");
    assert_eq!(header(s, "apns-priority"), "10");
    assert_eq!(header(s, "apns-topic"), "org.plutos.phone");
    assert_eq!(header(s, "apns-expiration"), "1800000000");
    assert_eq!(header(s, "apns-collapse-id"), "q");
    assert_eq!(s.body, payload::APNS_BODY);
    let iat = check_jwt(header(s, "authorization"), &public);
    assert!((before..=unix_now()).contains(&iat), "iat {iat}");
}

#[tokio::test]
async fn the_signing_token_is_reused_then_refreshed() {
    let fake = FakeApns::start().await;
    let (pem, public) = test_key();
    let c = ApnsConfig {
        refresh_every: Duration::from_millis(1500),
        ..fake.config(&pem)
    };
    let apns = ApnsSender::new(c, quiet()).unwrap();
    apns.send(&note(APNS)).await;
    apns.send(&note(APNS)).await;
    tokio::time::sleep(Duration::from_millis(1600)).await;
    apns.send(&note(APNS)).await;
    let seen = fake.seen();
    let auth: Vec<&str> = seen.iter().map(|s| header(s, "authorization")).collect();
    assert_eq!(auth[0], auth[1], "young token reused");
    assert_ne!(auth[1], auth[2], "old token replaced");
    let (first, second) = (check_jwt(auth[0], &public), check_jwt(auth[2], &public));
    assert!(second >= first + 1, "iat {first} then {second}");
}

#[test]
fn the_default_refresh_is_40_minutes() {
    let c = ApnsConfig::new(String::new(), KEY_ID.into(), TEAM_ID.into());
    assert_eq!(c.refresh_every, Duration::from_secs(40 * 60));
    assert_eq!(c.base, "https://api.push.apple.com");
    assert_eq!(c.topic, "org.plutos.phone");
}

#[tokio::test]
async fn apple_answers_map_to_outcomes() {
    let fake = FakeApns::start().await;
    let (pem, _) = test_key();
    let apns = ApnsSender::new(fake.config(&pem), quiet()).unwrap();
    let table = [
        (200, "", Outcome::Ok),
        (410, "Unregistered", Outcome::Gone),
        (410, "ExpiredToken", Outcome::Gone),
        (400, "BadDeviceToken", Outcome::Gone),
        (400, "DeviceTokenNotForTopic", Outcome::Gone),
        (429, "TooManyRequests", Outcome::Busy),
        (500, "InternalServerError", Outcome::Busy),
        (503, "ServiceUnavailable", Outcome::Busy),
        (400, "BadTopic", Outcome::Busy),
        (403, "InvalidProviderToken", Outcome::Busy),
        (413, "PayloadTooLarge", Outcome::Busy),
    ];
    for (status, reason, want) in table {
        fake.answer(status, reason);
        assert_eq!(apns.send(&note(APNS)).await, want, "{status} {reason}");
    }
}

#[tokio::test]
async fn an_expired_signing_token_is_replaced_at_once() {
    let fake = FakeApns::start().await;
    let (pem, _) = test_key();
    let apns = ApnsSender::new(fake.config(&pem), quiet()).unwrap();
    fake.answer(403, "ExpiredProviderToken");
    assert_eq!(apns.send(&note(APNS)).await, Outcome::Busy);
    // iat has whole seconds: make sure the new token differs in it too.
    tokio::time::sleep(Duration::from_millis(1100)).await;
    assert_eq!(apns.send(&note(APNS)).await, Outcome::Ok);
    let seen = fake.seen();
    assert_ne!(
        header(&seen[0], "authorization"),
        header(&seen[1], "authorization")
    );
}

#[tokio::test]
async fn no_connection_is_busy() {
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    drop(l);
    let (pem, _) = test_key();
    let c = ApnsConfig {
        base: format!("http://{addr}"),
        ..ApnsConfig::new(pem, KEY_ID.into(), TEAM_ID.into())
    };
    let apns = ApnsSender::new(c, quiet()).unwrap();
    assert_eq!(apns.send(&note(APNS)).await, Outcome::Busy);
}

#[tokio::test]
async fn bad_settings_are_refused_and_the_key_is_never_printed() {
    let (pem, _) = test_key();
    let ok = ApnsConfig::new(pem.clone(), KEY_ID.into(), TEAM_ID.into());
    assert!(ApnsSender::new(ok.clone(), quiet()).is_ok());
    let cases = [
        (
            ApnsConfig {
                key_pem: "not a key".into(),
                ..ok.clone()
            },
            ApnsError::Key,
        ),
        (
            ApnsConfig {
                key_pem: pem.replace("PRIVATE KEY", "PUBLIC KEY"),
                ..ok.clone()
            },
            ApnsError::Key,
        ),
        (
            ApnsConfig {
                key_id: "short".into(),
                ..ok.clone()
            },
            ApnsError::KeyId,
        ),
        (
            ApnsConfig {
                team_id: "TEAM/12345".into(),
                ..ok.clone()
            },
            ApnsError::TeamId,
        ),
        (
            ApnsConfig {
                topic: "org.plutos.phone/x".into(),
                ..ok.clone()
            },
            ApnsError::Topic,
        ),
        (
            ApnsConfig {
                base: "ftp://example.org".into(),
                ..ok.clone()
            },
            ApnsError::Base,
        ),
    ];
    for (c, want) in cases {
        assert_eq!(ApnsSender::new(c, quiet()).err(), Some(want));
    }
    let shown = format!("{ok:?}");
    assert!(!shown.contains("PRIVATE KEY"), "{shown}");
    assert!(!shown.contains(&pem[30..60]), "{shown}");
}

/// Sends a POST /push to the service; returns the body.
async fn post(addr: SocketAddr, body: &str) -> String {
    let req = format!(
        "POST /push HTTP/1.1\r\nhost: push\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
        body.len()
    );
    let mut s = TcpStream::connect(addr).await.unwrap();
    s.write_all(req.as_bytes()).await.unwrap();
    let mut out = String::new();
    let _ = s.read_to_string(&mut out).await;
    out.split_once("\r\n\r\n")
        .map(|(_, b)| b.to_string())
        .unwrap_or_default()
}

#[tokio::test]
async fn through_the_service_with_no_token_in_any_log_line() {
    let fake = FakeApns::start().await;
    let (pem, _) = test_key();
    let lines = Arc::new(Mutex::new(Vec::<String>::new()));
    let sink = lines.clone();
    let log: Log = Arc::new(move |l| sink.lock().unwrap().push(l.to_string()));
    let apns = ApnsSender::new(fake.config(&pem), log.clone()).unwrap();
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    let senders = Senders {
        apns: Some(Arc::new(apns)),
        fcm: None,
    };
    let config = Config {
        log,
        ..Config::default()
    };
    tokio::spawn(serve(l, config, senders, std::future::pending()));
    let token = |i: u32| format!("feedface{i:056x}");
    let req = |t: &str| {
        format!(
            r#"{{"v":1,"platform":"apns","token":"{t}","kind":"question","expires_in_secs":60}}"#
        )
    };
    assert_eq!(post(addr, &req(&token(1))).await, r#"{"result":"ok"}"#);
    fake.answer(400, "BadDeviceToken");
    assert_eq!(post(addr, &req(&token(2))).await, r#"{"result":"gone"}"#);
    fake.answer(429, "TooManyRequests");
    assert_eq!(post(addr, &req(&token(3))).await, r#"{"result":"busy"}"#);
    fake.answer(403, "ExpiredProviderToken");
    assert_eq!(post(addr, &req(&token(4))).await, r#"{"result":"busy"}"#);
    let lines = lines.lock().unwrap().clone();
    assert!(lines.iter().any(|l| l.contains("429")), "{lines:?}");
    for l in &lines {
        assert!(!l.contains("feedface"), "logged a token: {l}");
        assert!(!l.contains("bearer"), "logged a signing token: {l}");
    }
}
