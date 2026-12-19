//! plutos-push: sends a phone the fixed "your computer has a question"
//! notification, through Apple's push service or Firebase Cloud Messaging.
//!
//! Wire (plain HTTP/1.1; TLS is terminated by whatever fronts it):
//!
//! ```text
//! POST /push
//! {"v":1,"platform":"apns"|"fcm","token":"…","kind":"question","expires_in_secs":N}
//! → 200 {"result":"ok"|"gone"|"busy"|"off"}
//! → 400 {"error":"<fixed word>"}  413 over 1 KiB  404 / 405 elsewhere
//! GET /healthz → ok
//! ```
//!
//! It builds the whole message itself ([`payload`]): key names only, no
//! question, no names, no count. It keeps no list of tokens and never logs
//! one; only rate-limit counters live in memory ([`Limits`]).

pub mod apns;
mod limits;
pub mod payload;
mod request;
mod sender;

use std::convert::Infallible;
use std::future::Future;
use std::io;
use std::net::IpAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use bytes::Bytes;
use http_body_util::{BodyExt, Full, LengthLimitError, Limited};
use hyper::body::Incoming;
use hyper::header::{CONTENT_LENGTH, CONTENT_TYPE, HeaderMap, HeaderValue};
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Method, Request, Response, StatusCode};
use hyper_util::rt::{TokioIo, TokioTimer};
use tokio::net::TcpListener;
use tokio::sync::Semaphore;

use limits::Limiter;

pub use limits::Limits;
pub use request::{FIELDS, Platform, PushRequest, Refusal, Token, parse};
pub use sender::{FakeSender, Notification, Outcome, SendFuture, Sender, Senders, Sent};

/// Where log lines go: stderr by default. A line never holds a token.
pub type Log = Arc<dyn Fn(&str) + Send + Sync>;

/// Settings. Every field has a safe default.
#[derive(Clone)]
pub struct Config {
    /// Largest request body, in bytes (over: 413).
    pub max_body_bytes: usize,
    /// Longest a push may wait for delivery; longer requests are lowered to it.
    pub max_expiry_secs: u32,
    /// Rate limits; over any of them a request answers `busy`.
    pub limits: Limits,
    /// Take the caller's address from the last `X-Forwarded-For` entry. Only
    /// behind a proxy that sets it; otherwise anyone could pick their own.
    pub trust_forwarded_for: bool,
    /// How long a sender may take before the answer is `busy`.
    pub send_timeout: Duration,
    /// How long a caller may take to send its request.
    pub read_timeout: Duration,
    /// Most connections at once; more are closed at once.
    pub max_connections: usize,
    /// How long one connection may live. After that it finishes the request
    /// in hand and closes, so a client that never reads its replies can't
    /// keep a slot.
    pub max_connection_age: Duration,
    /// Where log lines go.
    pub log: Log,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            max_body_bytes: 1024,
            max_expiry_secs: 600,
            limits: Limits::default(),
            trust_forwarded_for: false,
            send_timeout: Duration::from_secs(10),
            read_timeout: Duration::from_secs(5),
            max_connections: 1024,
            max_connection_age: Duration::from_secs(60),
            log: Arc::new(|line| eprintln!("{line}")),
        }
    }
}

/// Serves until `shutdown` completes.
pub async fn serve(
    listener: TcpListener,
    config: Config,
    senders: Senders,
    shutdown: impl Future<Output = ()> + Send + 'static,
) -> io::Result<()> {
    let state = Arc::new(State {
        limiter: Mutex::new(Limiter::new(config.limits.clone(), Instant::now())),
        config,
        senders,
    });
    let slots = Arc::new(Semaphore::new(state.config.max_connections));
    tokio::pin!(shutdown);
    loop {
        tokio::select! {
            _ = &mut shutdown => break,
            accepted = listener.accept() => {
                let Ok((stream, peer)) = accepted else {
                    // Out of file descriptors, say: don't spin.
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    continue;
                };
                let Ok(slot) = slots.clone().try_acquire_owned() else { continue };
                let st = state.clone();
                tokio::spawn(async move {
                    let c = &st.config;
                    let (read_timeout, age) = (c.read_timeout, c.max_connection_age);
                    let grace = c.send_timeout + c.read_timeout;
                    let svc = service_fn(move |req| {
                        let st = st.clone();
                        async move { Ok::<_, Infallible>(route(&st, peer.ip(), req).await) }
                    });
                    let conn = http1::Builder::new()
                        .timer(TokioTimer::new())
                        .header_read_timeout(read_timeout)
                        .max_buf_size(16 * 1024)
                        .serve_connection(TokioIo::new(stream), svc);
                    tokio::pin!(conn);
                    tokio::select! {
                        _ = conn.as_mut() => {}
                        _ = tokio::time::sleep(age) => {
                            // Finish the request in hand, then close; a client
                            // that never reads gets no longer than `grace`.
                            conn.as_mut().graceful_shutdown();
                            let _ = tokio::time::timeout(grace, conn.as_mut()).await;
                        }
                    }
                    drop(slot);
                });
            }
        }
    }
    Ok(())
}

struct State {
    config: Config,
    senders: Senders,
    limiter: Mutex<Limiter>,
}

type Answer = Response<Full<Bytes>>;

async fn route(st: &State, peer: IpAddr, req: Request<Incoming>) -> Answer {
    match (req.method(), req.uri().path()) {
        (&Method::GET, "/healthz") => answer(StatusCode::OK, "text/plain", "ok".into()),
        (&Method::POST, "/push") => push(st, peer, req).await,
        (_, "/healthz" | "/push") => {
            answer(StatusCode::METHOD_NOT_ALLOWED, "text/plain", "".into())
        }
        _ => answer(StatusCode::NOT_FOUND, "text/plain", "".into()),
    }
}

async fn push(st: &State, peer: IpAddr, req: Request<Incoming>) -> Answer {
    let c = &st.config;
    let declared = req
        .headers()
        .get(CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<u64>().ok());
    if declared.is_some_and(|n| n > c.max_body_bytes as u64) {
        return refuse(StatusCode::PAYLOAD_TOO_LARGE, "too-large");
    }
    let addr = caller(c, peer, req.headers());
    let body = Limited::new(req.into_body(), c.max_body_bytes).collect();
    let body = match tokio::time::timeout(c.read_timeout, body).await {
        Ok(Ok(b)) => b.to_bytes(),
        Ok(Err(e)) if e.downcast_ref::<LengthLimitError>().is_some() => {
            return refuse(StatusCode::PAYLOAD_TOO_LARGE, "too-large");
        }
        _ => return refuse(StatusCode::BAD_REQUEST, "bad-body"),
    };
    let r = match parse(&body, c.max_expiry_secs) {
        Ok(r) => r,
        Err(why) => return refuse(StatusCode::BAD_REQUEST, why.as_str()),
    };
    let platform = r.platform;
    let Some(sender) = st.senders.get(platform) else {
        return result(Outcome::Off);
    };
    let admitted = st.limiter.lock().unwrap_or_else(|e| e.into_inner()).admit(
        addr,
        r.token.expose(),
        Instant::now(),
    );
    if !admitted {
        return result(Outcome::Busy);
    }
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let n = Notification {
        platform,
        token: r.token,
        expires_at_unix: now + u64::from(r.expires_in_secs),
        ttl_secs: r.expires_in_secs,
    };
    match tokio::time::timeout(c.send_timeout, sender.send(&n)).await {
        Ok(outcome) => result(outcome),
        Err(_) => {
            (c.log)(&format!(
                "plutos-push: {} send timed out",
                platform.as_str()
            ));
            result(Outcome::Busy)
        }
    }
}

/// The caller's address: the TCP peer, or behind a trusted proxy the last
/// `X-Forwarded-For` entry (the one the proxy itself added).
fn caller(c: &Config, peer: IpAddr, headers: &HeaderMap) -> IpAddr {
    if !c.trust_forwarded_for {
        return peer;
    }
    headers
        .get_all("x-forwarded-for")
        .iter()
        .next_back()
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.rsplit(',').next())
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or(peer)
}

fn result(o: Outcome) -> Answer {
    let body = format!(r#"{{"result":"{}"}}"#, o.as_str());
    answer(StatusCode::OK, "application/json", body.into())
}

fn refuse(status: StatusCode, why: &str) -> Answer {
    let body = format!(r#"{{"error":"{why}"}}"#);
    answer(status, "application/json", body.into())
}

fn answer(status: StatusCode, content_type: &'static str, body: Bytes) -> Answer {
    let mut r = Response::new(Full::new(body));
    *r.status_mut() = status;
    r.headers_mut()
        .insert(CONTENT_TYPE, HeaderValue::from_static(content_type));
    r
}
