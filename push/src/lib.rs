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

mod limits;
pub mod payload;
mod request;
mod sender;

use std::future::Future;
use std::io;
use std::sync::Arc;
use std::time::Duration;

use tokio::net::TcpListener;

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
    let _ = (listener, config, senders);
    shutdown.await;
    unimplemented!("tests first")
}
