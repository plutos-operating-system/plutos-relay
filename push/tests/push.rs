use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use plutos_push::{Config, FakeSender, Limits, Outcome, Platform, Senders, Token, payload, serve};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

const APNS: &str = "a1b2c3d4e5f60718293a4b5c6d7e8f90a1b2c3d4e5f60718293a4b5c6d7e8f90";

fn fcm_token() -> String {
    format!("dTestTok:APA91b{}", "Zq9_-".repeat(30))
}

/// The bytes the design fixes, written out by hand.
const GOLDEN_APNS: &str = r#"{"aps":{"alert":{"title-loc-key":"PUSH_Q_TITLE","loc-key":"PUSH_Q_BODY"},"sound":"default","interruption-level":"time-sensitive","thread-id":"q"}}"#;

fn golden_fcm(token: &str, ttl: u32) -> String {
    format!(
        r#"{{"message":{{"token":"{token}","android":{{"priority":"high","ttl":"{ttl}s","collapse_key":"q","notification":{{"title_loc_key":"push_q_title","body_loc_key":"push_q_body","channel_id":"questions","tag":"q"}}}}}}}}"#
    )
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

struct Fakes {
    apns: Arc<FakeSender>,
    fcm: Arc<FakeSender>,
}

fn fakes() -> (Fakes, Senders) {
    let apns = FakeSender::new(Platform::Apns);
    let fcm = FakeSender::new(Platform::Fcm);
    let senders = Senders {
        apns: Some(apns.clone()),
        fcm: Some(fcm.clone()),
    };
    (Fakes { apns, fcm }, senders)
}

async fn start(config: Config, senders: Senders) -> SocketAddr {
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    tokio::spawn(serve(l, config, senders, std::future::pending()));
    addr
}

/// Sends raw bytes, reads the whole answer: (status, body).
async fn raw(addr: SocketAddr, request: &[u8]) -> (u16, String) {
    let mut s = TcpStream::connect(addr).await.unwrap();
    s.write_all(request).await.unwrap();
    let mut out = Vec::new();
    // A refusal may close before reading everything: keep what arrived.
    let _ = tokio::time::timeout(Duration::from_secs(10), s.read_to_end(&mut out))
        .await
        .expect("no answer");
    let out = String::from_utf8_lossy(&out).into_owned();
    let status = out
        .get(9..12)
        .and_then(|c| c.parse().ok())
        .unwrap_or_else(|| panic!("not HTTP: {out:?}"));
    let body = out.split_once("\r\n\r\n").map(|(_, b)| b).unwrap_or("");
    (status, body.to_string())
}

async fn post_with(addr: SocketAddr, body: &str, headers: &str) -> (u16, String) {
    let req = format!(
        "POST /push HTTP/1.1\r\nhost: push\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n{headers}\r\n{body}",
        body.len()
    );
    raw(addr, req.as_bytes()).await
}

async fn post(addr: SocketAddr, body: &str) -> (u16, String) {
    post_with(addr, body, "").await
}

fn req(platform: &str, token: &str, secs: u64) -> String {
    format!(
        r#"{{"v":1,"platform":"{platform}","token":"{token}","kind":"question","expires_in_secs":{secs}}}"#
    )
}

fn result(word: &str) -> (u16, String) {
    (200, format!(r#"{{"result":"{word}"}}"#))
}

fn refused(word: &str) -> (u16, String) {
    (400, format!(r#"{{"error":"{word}"}}"#))
}

#[tokio::test]
async fn apns_gets_the_golden_body_and_headers() {
    let (f, senders) = fakes();
    let a = start(Config::default(), senders).await;
    let before = unix_now();
    assert_eq!(post(a, &req("apns", APNS, 540)).await, result("ok"));
    let after = unix_now();
    let sent = f.apns.sent();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].token.expose(), APNS);
    assert_eq!(sent[0].body, GOLDEN_APNS.as_bytes());
    let h = &sent[0].headers;
    let names: Vec<&str> = h.iter().map(|(k, _)| k.as_str()).collect();
    assert_eq!(
        names,
        [
            "apns-push-type",
            "apns-priority",
            "apns-topic",
            "apns-expiration",
            "apns-collapse-id"
        ]
    );
    assert_eq!(h[0].1, "alert");
    assert_eq!(h[1].1, "10");
    assert_eq!(h[2].1, "org.plutos.phone");
    let exp: u64 = h[3].1.parse().unwrap();
    assert!((before + 540..=after + 540).contains(&exp), "expiry {exp}");
    assert_eq!(h[4].1, "q");
    assert!(f.fcm.sent().is_empty());
}

#[tokio::test]
async fn fcm_gets_the_golden_body() {
    let (f, senders) = fakes();
    let a = start(Config::default(), senders).await;
    let t = fcm_token();
    assert_eq!(post(a, &req("fcm", &t, 300)).await, result("ok"));
    let sent = f.fcm.sent();
    assert_eq!(sent.len(), 1);
    assert!(sent[0].headers.is_empty());
    assert_eq!(
        String::from_utf8(sent[0].body.clone()).unwrap(),
        golden_fcm(&t, 300)
    );
    assert!(f.apns.sent().is_empty());
}

#[test]
fn the_payload_functions_give_the_golden_bytes() {
    assert_eq!(payload::APNS_BODY, GOLDEN_APNS.as_bytes());
    let t = fcm_token();
    let token = Token::new(Platform::Fcm, &t).unwrap();
    assert_eq!(
        payload::fcm_body(&token, 600),
        golden_fcm(&t, 600).into_bytes()
    );
    let h = payload::apns_headers("org.example.app", 1_800_000_000);
    let h: Vec<(&str, &str)> = h.iter().map(|(k, v)| (*k, v.as_str())).collect();
    assert_eq!(
        h,
        [
            ("apns-push-type", "alert"),
            ("apns-priority", "10"),
            ("apns-topic", "org.example.app"),
            ("apns-expiration", "1800000000"),
            ("apns-collapse-id", "q"),
        ]
    );
}

#[tokio::test]
async fn expiry_is_capped_at_600_seconds() {
    let (f, senders) = fakes();
    let a = start(Config::default(), senders).await;
    let before = unix_now();
    assert_eq!(post(a, &req("apns", APNS, 86_400)).await, result("ok"));
    let after = unix_now();
    let exp: u64 = f.apns.sent()[0].headers[3].1.parse().unwrap();
    assert!((before + 600..=after + 600).contains(&exp), "expiry {exp}");
    let t = fcm_token();
    assert_eq!(post(a, &req("fcm", &t, 3600)).await, result("ok"));
    assert_eq!(f.fcm.sent()[0].body, golden_fcm(&t, 600).into_bytes());
}

#[tokio::test]
async fn every_sender_answer_is_passed_on() {
    let (f, senders) = fakes();
    let a = start(Config::default(), senders).await;
    for (i, o) in [Outcome::Ok, Outcome::Gone, Outcome::Busy]
        .into_iter()
        .enumerate()
    {
        f.apns.answer(o);
        // A fresh token each time, so no limit is reached.
        let token = format!("{:064x}", i + 1);
        assert_eq!(post(a, &req("apns", &token, 60)).await, result(o.as_str()));
    }
}

#[tokio::test]
async fn without_keys_the_answer_is_off() {
    let a = start(Config::default(), Senders::none()).await;
    assert_eq!(post(a, &req("apns", APNS, 60)).await, result("off"));
    assert_eq!(post(a, &req("fcm", &fcm_token(), 60)).await, result("off"));
    // Only one platform with keys: the other is off.
    let apns = FakeSender::new(Platform::Apns);
    let b = start(
        Config::default(),
        Senders {
            apns: Some(apns.clone()),
            fcm: None,
        },
    )
    .await;
    assert_eq!(post(b, &req("fcm", &fcm_token(), 60)).await, result("off"));
    assert_eq!(post(b, &req("apns", APNS, 60)).await, result("ok"));
    assert_eq!(apns.sent().len(), 1);
}

#[tokio::test]
async fn bad_requests_are_refused_and_nothing_is_sent() {
    let (f, senders) = fakes();
    let a = start(Config::default(), senders).await;
    let cases = [
        (
            format!(
                r#"{{"v":1,"platform":"apns","token":"{APNS}","kind":"question","expires_in_secs":60,"question":"Delete 5 files?"}}"#
            ),
            "unknown-field",
        ),
        (
            format!(r#"{{"v":1,"platform":"apns","token":"{APNS}","kind":"question"}}"#),
            "missing-field",
        ),
        (
            req("apns", APNS, 60).replace("question", "task-finished"),
            "bad-kind",
        ),
        (req("web", APNS, 60), "bad-platform"),
        (
            req("apns", APNS, 60).replace(r#""v":1"#, r#""v":2"#),
            "bad-version",
        ),
        (req("apns", "../../3/device/x", 60), "bad-token"),
        (req("apns", &fcm_token(), 60), "bad-token"),
        (req("apns", APNS, 0), "bad-expiry"),
        ("{".to_string(), "not-json"),
        ("".to_string(), "not-json"),
    ];
    for (body, word) in cases {
        assert_eq!(post(a, &body).await, refused(word), "{body}");
    }
    assert!(f.apns.sent().is_empty());
    assert!(f.fcm.sent().is_empty());
}

#[tokio::test]
async fn bodies_over_1_kib_are_refused() {
    let (f, senders) = fakes();
    let a = start(Config::default(), senders).await;
    // Valid JSON, padded past the limit with spaces.
    let big = format!("{}{}", req("apns", APNS, 60), " ".repeat(1024));
    assert_eq!(post(a, &big).await.0, 413);
    // The same without a length up front (chunked).
    let chunk = format!("{:x}\r\n{big}\r\n0\r\n\r\n", big.len());
    let r = format!(
        "POST /push HTTP/1.1\r\nhost: push\r\ntransfer-encoding: chunked\r\nconnection: close\r\n\r\n{chunk}"
    );
    assert_eq!(raw(a, r.as_bytes()).await.0, 413);
    // Exactly at the limit is fine.
    let fits = format!("{:<1024}", req("apns", APNS, 60));
    assert_eq!(fits.len(), 1024);
    assert_eq!(post(a, &fits).await, result("ok"));
    assert_eq!(f.apns.sent().len(), 1);
}

#[tokio::test]
async fn per_token_limit_then_busy() {
    let (f, senders) = fakes();
    let a = start(Config::default(), senders).await;
    for _ in 0..3 {
        assert_eq!(post(a, &req("apns", APNS, 60)).await, result("ok"));
    }
    assert_eq!(post(a, &req("apns", APNS, 60)).await, result("busy"));
    assert_eq!(f.apns.sent().len(), 3, "a busy answer sends nothing");
    // Another phone is not held up.
    let other = format!("{:064x}", 7);
    assert_eq!(post(a, &req("apns", &other, 60)).await, result("ok"));
}

#[tokio::test]
async fn per_address_limit_then_busy() {
    let (f, senders) = fakes();
    let a = start(Config::default(), senders).await;
    for i in 0..60 {
        let t = format!("{:064x}", i + 1);
        assert_eq!(
            post(a, &req("apns", &t, 60)).await,
            result("ok"),
            "push {i}"
        );
    }
    let t = format!("{:064x}", 1000);
    assert_eq!(post(a, &req("apns", &t, 60)).await, result("busy"));
    assert_eq!(f.apns.sent().len(), 60);
}

#[tokio::test]
async fn forwarded_for_is_used_only_when_trusted() {
    let limits = Limits {
        addr_burst: 1,
        addr_every: Duration::from_secs(3600),
        ..Limits::default()
    };
    let token = |i: u32| format!("{:064x}", i + 1);
    // Not trusted: a made-up header does not get around the limit.
    let (_, senders) = fakes();
    let a = start(
        Config {
            limits: limits.clone(),
            ..Config::default()
        },
        senders,
    )
    .await;
    assert_eq!(
        post_with(
            a,
            &req("apns", &token(1), 60),
            "x-forwarded-for: 198.51.100.1\r\n"
        )
        .await,
        result("ok")
    );
    assert_eq!(
        post_with(
            a,
            &req("apns", &token(2), 60),
            "x-forwarded-for: 198.51.100.2\r\n"
        )
        .await,
        result("busy")
    );
    // Trusted (behind the proxy): each caller has its own limit, taken
    // from the last entry, which the proxy wrote.
    let (_, senders) = fakes();
    let b = start(
        Config {
            limits,
            trust_forwarded_for: true,
            ..Config::default()
        },
        senders,
    )
    .await;
    let one = "x-forwarded-for: 203.0.113.9, 198.51.100.1\r\n";
    let two = "x-forwarded-for: 198.51.100.1, 198.51.100.2\r\n";
    assert_eq!(
        post_with(b, &req("apns", &token(3), 60), one).await,
        result("ok")
    );
    assert_eq!(
        post_with(b, &req("apns", &token(4), 60), two).await,
        result("ok")
    );
    assert_eq!(
        post_with(b, &req("apns", &token(5), 60), one).await,
        result("busy")
    );
}

#[tokio::test]
async fn the_global_cap_then_busy() {
    let (_, senders) = fakes();
    let a = start(
        Config {
            limits: Limits {
                global_burst: 5,
                global_every: Duration::from_secs(3600),
                ..Limits::default()
            },
            trust_forwarded_for: true,
            ..Config::default()
        },
        senders,
    )
    .await;
    for i in 0..5 {
        let from = format!("x-forwarded-for: 198.51.100.{i}\r\n");
        let t = format!("{:064x}", i + 1);
        assert_eq!(
            post_with(a, &req("apns", &t, 60), &from).await,
            result("ok")
        );
    }
    let t = format!("{:064x}", 99);
    let from = "x-forwarded-for: 198.51.100.99\r\n";
    assert_eq!(
        post_with(a, &req("apns", &t, 60), from).await,
        result("busy")
    );
}

#[tokio::test]
async fn a_slow_sender_is_busy() {
    let (f, senders) = fakes();
    let a = start(
        Config {
            send_timeout: Duration::from_millis(200),
            ..Config::default()
        },
        senders,
    )
    .await;
    f.apns.delay(Duration::from_secs(5));
    assert_eq!(post(a, &req("apns", APNS, 60)).await, result("busy"));
}

#[tokio::test]
async fn healthz_and_other_paths() {
    let a = start(Config::default(), Senders::none()).await;
    let (code, body) = raw(
        a,
        b"GET /healthz HTTP/1.1\r\nhost: x\r\nconnection: close\r\n\r\n",
    )
    .await;
    assert_eq!((code, body.as_str()), (200, "ok"));
    let (code, _) = raw(
        a,
        b"GET /push HTTP/1.1\r\nhost: x\r\nconnection: close\r\n\r\n",
    )
    .await;
    assert_eq!(code, 405);
    let (code, _) = raw(
        a,
        b"GET /r/abc HTTP/1.1\r\nhost: x\r\nconnection: close\r\n\r\n",
    )
    .await;
    assert_eq!(code, 404);
}

/// Every path a request can take, with tokens easy to spot: no log line
/// may hold any of them, or even a recognisable part.
#[tokio::test]
async fn no_token_is_ever_logged() {
    let lines = Arc::new(Mutex::new(Vec::<String>::new()));
    let sink = lines.clone();
    let (f, senders) = fakes();
    let a = start(
        Config {
            send_timeout: Duration::from_millis(200),
            limits: Limits {
                token_burst: 1,
                ..Limits::default()
            },
            log: Arc::new(move |l| sink.lock().unwrap().push(l.to_string())),
            ..Config::default()
        },
        senders,
    )
    .await;
    // A fresh token per answer, so each answer really comes from the sender.
    let apns_n = |i: u32| format!("feedface{i:056x}");
    let fcm_n = |i: u32| format!("CAFEBABEtoken{i}:{}", "SECRETSECRET".repeat(10));
    for (i, o) in [Outcome::Ok, Outcome::Gone, Outcome::Busy]
        .into_iter()
        .enumerate()
    {
        f.apns.answer(o);
        f.fcm.answer(o);
        let i = i as u32;
        assert_eq!(
            post(a, &req("apns", &apns_n(i), 60)).await,
            result(o.as_str())
        );
        assert_eq!(
            post(a, &req("fcm", &fcm_n(i), 60)).await,
            result(o.as_str())
        );
    }
    assert_eq!(f.apns.sent().len(), 3);
    assert_eq!(f.fcm.sent().len(), 3);
    let (apns, fcm) = (apns_n(0), fcm_n(0));
    // Over the limit, slow, refused for other reasons, and tokens in the
    // wrong places.
    assert_eq!(post(a, &req("apns", &apns, 60)).await, result("busy"));
    assert_eq!(post(a, &req("fcm", &fcm, 60)).await, result("busy"));
    f.apns.delay(Duration::from_secs(5));
    post(a, &req("apns", &format!("{:064x}", 0xdead_beef_u64), 60)).await;
    post(a, &req("apns", &apns, 0)).await;
    post(a, &req("fcm", &apns, 60)).await;
    post(a, &req("apns", &fcm, 60)).await;
    post(a, &req(&apns, &apns, 60)).await;
    post(a, &format!(r#"{{"{fcm}":1}}"#)).await;
    post(
        a,
        &format!("{}{}", req("apns", &apns, 60), " ".repeat(2000)),
    )
    .await;
    let off = start(
        Config {
            log: {
                let sink = lines.clone();
                Arc::new(move |l| sink.lock().unwrap().push(l.to_string()))
            },
            ..Config::default()
        },
        Senders::none(),
    )
    .await;
    post(off, &req("apns", &apns, 60)).await;

    let lines = lines.lock().unwrap().clone();
    assert!(!lines.is_empty(), "the slow send should have been logged");
    for l in &lines {
        for secret in ["feedface", "deadbeef", "CAFEBABE", "SECRETSECRET"] {
            assert!(
                !l.to_lowercase().contains(&secret.to_lowercase()),
                "logged a token: {l}"
            );
        }
    }
}

#[tokio::test]
async fn changing_the_case_of_a_token_does_not_get_round_its_limit() {
    let (f, senders) = fakes();
    let a = start(Config::default(), senders).await;
    for _ in 0..3 {
        assert_eq!(post(a, &req("apns", APNS, 60)).await, result("ok"));
    }
    let upper = APNS.to_uppercase();
    let mixed: String = APNS
        .chars()
        .enumerate()
        .map(|(i, c)| {
            if i % 2 == 0 {
                c.to_ascii_uppercase()
            } else {
                c
            }
        })
        .collect();
    assert_eq!(post(a, &req("apns", &upper, 60)).await, result("busy"));
    assert_eq!(post(a, &req("apns", &mixed, 60)).await, result("busy"));
    let sent = f.apns.sent();
    assert_eq!(sent.len(), 3);
    assert!(sent.iter().all(|s| s.token.expose() == APNS));
}

/// One healthz request on a new connection; its status, if any came back.
async fn try_healthz(addr: SocketAddr) -> Option<u16> {
    let mut s = TcpStream::connect(addr).await.ok()?;
    s.write_all(b"GET /healthz HTTP/1.1\r\nhost: x\r\nconnection: close\r\n\r\n")
        .await
        .ok()?;
    let mut out = Vec::new();
    let _ = tokio::time::timeout(Duration::from_secs(1), s.read_to_end(&mut out)).await;
    String::from_utf8_lossy(&out).get(9..12)?.parse().ok()
}

#[tokio::test]
async fn a_client_that_never_reads_cannot_keep_its_slot() {
    let a = start(
        Config {
            max_connections: 1,
            max_connection_age: Duration::from_millis(500),
            ..Config::default()
        },
        Senders::none(),
    )
    .await;
    // It keeps sending requests on one connection and never reads a reply.
    let mut hog = TcpStream::connect(a).await.unwrap();
    let hogging = tokio::spawn(async move {
        for _ in 0..200 {
            let r = hog.write_all(b"GET /healthz HTTP/1.1\r\nhost: x\r\n\r\n");
            if r.await.is_err() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    });
    tokio::time::sleep(Duration::from_millis(100)).await;
    let mut served = false;
    for _ in 0..40 {
        if try_healthz(a).await == Some(200) {
            served = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    hogging.abort();
    assert!(
        served,
        "the only slot was held by a client that never reads"
    );
}

#[tokio::test]
async fn a_client_whose_buffers_are_full_is_cut_off_after_the_grace() {
    // Grace is send_timeout + read_timeout: 400 ms here.
    let a = start(
        Config {
            max_connections: 1,
            max_connection_age: Duration::from_millis(300),
            send_timeout: Duration::from_millis(200),
            read_timeout: Duration::from_millis(200),
            ..Config::default()
        },
        Senders::none(),
    )
    .await;
    // A tiny receive window, never read: the service's replies back up
    // until its writes block, so a graceful close can't finish by itself.
    let sock = tokio::net::TcpSocket::new_v4().unwrap();
    sock.set_recv_buffer_size(4096).unwrap();
    let hog = sock.connect(a).await.unwrap();
    let (_unread, mut w) = hog.into_split();
    let hogging = tokio::spawn(async move {
        let chunk = "GET /healthz HTTP/1.1\r\nhost: x\r\n\r\n".repeat(1000);
        while w.write_all(chunk.as_bytes()).await.is_ok() {}
    });
    tokio::time::sleep(Duration::from_millis(100)).await;
    let mut served = false;
    for _ in 0..50 {
        if try_healthz(a).await == Some(200) {
            served = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    hogging.abort();
    assert!(served, "a client with full buffers kept the only slot");
}
