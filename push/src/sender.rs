//! Who actually sends: one [`Sender`] per platform. R1 has only the fake;
//! a platform with no sender (no keys) answers `off`.

use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::payload;
use crate::{Platform, Token};

/// The answer to a push request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// Handed to Apple or Google.
    Ok,
    /// The token is no longer valid: the computer should forget it.
    Gone,
    /// Not sent now (a limit, or the push network refused or failed for
    /// now). The computer may try once more later.
    Busy,
    /// This service cannot send to that platform (it has no keys).
    Off,
}

impl Outcome {
    /// The wire word.
    pub fn as_str(self) -> &'static str {
        match self {
            Outcome::Ok => "ok",
            Outcome::Gone => "gone",
            Outcome::Busy => "busy",
            Outcome::Off => "off",
        }
    }
}

/// One push to send.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Notification {
    pub platform: Platform,
    pub token: Token,
    /// When Apple drops it if undelivered, in seconds since 1970.
    pub expires_at_unix: u64,
    /// How long Google keeps it if undelivered, in seconds.
    pub ttl_secs: u32,
}

/// What a sender's `send` returns.
pub type SendFuture<'a> = Pin<Box<dyn Future<Output = Outcome> + Send + 'a>>;

/// Sends one notification to one push network.
pub trait Sender: Send + Sync {
    fn send<'a>(&'a self, n: &'a Notification) -> SendFuture<'a>;
}

/// The sender for each platform; `None` answers `off`.
#[derive(Clone, Default)]
pub struct Senders {
    pub apns: Option<Arc<dyn Sender>>,
    pub fcm: Option<Arc<dyn Sender>>,
}

impl Senders {
    /// No keys at all: every request answers `off`.
    pub fn none() -> Senders {
        Senders::default()
    }

    pub(crate) fn get(&self, platform: Platform) -> Option<&Arc<dyn Sender>> {
        match platform {
            Platform::Apns => self.apns.as_ref(),
            Platform::Fcm => self.fcm.as_ref(),
        }
    }
}

/// The request a real sender would make, as a fake one recorded it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sent {
    pub token: Token,
    /// APNs headers (none for FCM).
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

/// A sender that sends nothing: it records the exact request a real one
/// would make and answers what it is told to (`ok` by default). For tests
/// here and in the link service's tests.
pub struct FakeSender {
    platform: Platform,
    answer: Mutex<Outcome>,
    delay: Mutex<Duration>,
    sent: Mutex<Vec<Sent>>,
}

impl FakeSender {
    pub fn new(platform: Platform) -> Arc<FakeSender> {
        Arc::new(FakeSender {
            platform,
            answer: Mutex::new(Outcome::Ok),
            delay: Mutex::new(Duration::ZERO),
            sent: Mutex::new(Vec::new()),
        })
    }

    /// What every later send answers.
    pub fn answer(&self, outcome: Outcome) {
        *lock(&self.answer) = outcome;
    }

    /// How long every later send takes before answering.
    pub fn delay(&self, d: Duration) {
        *lock(&self.delay) = d;
    }

    /// Everything sent so far, oldest first.
    pub fn sent(&self) -> Vec<Sent> {
        lock(&self.sent).clone()
    }
}

impl Sender for FakeSender {
    fn send<'a>(&'a self, n: &'a Notification) -> SendFuture<'a> {
        let (headers, body) = match self.platform {
            Platform::Apns => (
                payload::apns_headers(payload::APNS_TOPIC, n.expires_at_unix)
                    .into_iter()
                    .map(|(k, v)| (k.to_string(), v))
                    .collect(),
                payload::APNS_BODY.to_vec(),
            ),
            Platform::Fcm => (Vec::new(), payload::fcm_body(&n.token, n.ttl_secs)),
        };
        lock(&self.sent).push(Sent {
            token: n.token.clone(),
            headers,
            body,
        });
        let delay = *lock(&self.delay);
        let answer = *lock(&self.answer);
        Box::pin(async move {
            if !delay.is_zero() {
                tokio::time::sleep(delay).await;
            }
            answer
        })
    }
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}
