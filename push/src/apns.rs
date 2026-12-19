//! The Apple push client: APNs over HTTP/2 with a signing token (ES256),
//! made from the team's `.p8` key and refreshed every 40 minutes (Apple
//! accepts tokens 20 to 60 minutes old).
//!
//! Answers: 200 is `ok`; 410, or 400 with `BadDeviceToken` or
//! `DeviceTokenNotForTopic`, is `gone`; anything else (429, 5xx, a refused
//! signing token, no connection) is `busy`. An `ExpiredProviderToken` makes
//! the next push sign a new token. Log lines hold the status and Apple's
//! reason word, never a token.

use std::fmt;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use bytes::Bytes;
use http_body_util::{BodyExt, Full, Limited};
use hyper::Request;
use hyper_rustls::HttpsConnector;
use hyper_util::client::legacy::Client;
use hyper_util::client::legacy::connect::HttpConnector;
use hyper_util::rt::TokioExecutor;
use ring::rand::SystemRandom;
use ring::signature::{ECDSA_P256_SHA256_FIXED_SIGNING, EcdsaKeyPair};
use rustls::pki_types::PrivatePkcs8KeyDer;
use rustls::pki_types::pem::PemObject;

use crate::{Log, Notification, Outcome, SendFuture, Sender, payload};

/// Apple's production push service.
pub const PRODUCTION: &str = "https://api.push.apple.com";
/// Apple's sandbox, for debug builds of the app.
pub const SANDBOX: &str = "https://api.sandbox.push.apple.com";

/// What the Apple client needs. The key is the `.p8` file's text.
#[derive(Clone)]
pub struct ApnsConfig {
    /// The `.p8` file: a P-256 key in PKCS#8 PEM.
    pub key_pem: String,
    /// The key's 10-character id.
    pub key_id: String,
    /// The team's 10-character id.
    pub team_id: String,
    /// The app's bundle id.
    pub topic: String,
    /// [`PRODUCTION`] or [`SANDBOX`] (tests use a local `http://` server).
    pub base: String,
    /// How long one signing token is used before a new one is signed.
    pub refresh_every: Duration,
}

impl ApnsConfig {
    /// Production, the store app's topic, a new signing token every 40 minutes.
    pub fn new(key_pem: String, key_id: String, team_id: String) -> ApnsConfig {
        ApnsConfig {
            key_pem,
            key_id,
            team_id,
            topic: payload::APNS_TOPIC.to_string(),
            base: PRODUCTION.to_string(),
            refresh_every: Duration::from_secs(40 * 60),
        }
    }
}

impl fmt::Debug for ApnsConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ApnsConfig")
            .field("key_pem", &"(hidden)")
            .field("key_id", &self.key_id)
            .field("team_id", &self.team_id)
            .field("topic", &self.topic)
            .field("base", &self.base)
            .field("refresh_every", &self.refresh_every)
            .finish()
    }
}

/// Why an Apple client could not be made.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApnsError {
    /// The key is not a P-256 key in PKCS#8 PEM.
    Key,
    /// The key id is not 10 letters and digits.
    KeyId,
    /// The team id is not 10 letters and digits.
    TeamId,
    /// The topic is not a bundle id.
    Topic,
    /// The base is not an `https://` or `http://` address.
    Base,
    /// TLS could not be set up.
    Tls,
}

impl fmt::Display for ApnsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            ApnsError::Key => "the key is not a P-256 key in PKCS#8 PEM (.p8)",
            ApnsError::KeyId => "the key id is not 10 letters and digits",
            ApnsError::TeamId => "the team id is not 10 letters and digits",
            ApnsError::Topic => "the topic is not a bundle id",
            ApnsError::Base => "the address is not https:// or http://",
            ApnsError::Tls => "TLS could not be set up",
        })
    }
}

impl std::error::Error for ApnsError {}

/// Sends pushes to Apple.
pub struct ApnsSender {
    key: EcdsaKeyPair,
    key_id: String,
    team_id: String,
    topic: String,
    base: String,
    refresh_every: Duration,
    rng: SystemRandom,
    jwt: Mutex<Option<(String, Instant)>>,
    client: Client<HttpsConnector<HttpConnector>, Full<Bytes>>,
    log: Log,
}

impl ApnsSender {
    /// Checks the settings and the key; connects on the first push.
    pub fn new(c: ApnsConfig, log: Log) -> Result<ApnsSender, ApnsError> {
        if !is_apple_id(&c.key_id) {
            return Err(ApnsError::KeyId);
        }
        if !is_apple_id(&c.team_id) {
            return Err(ApnsError::TeamId);
        }
        if !is_bundle_id(&c.topic) {
            return Err(ApnsError::Topic);
        }
        let base = c.base.trim_end_matches('/').to_string();
        if !is_base(&base) {
            return Err(ApnsError::Base);
        }
        let rng = SystemRandom::new();
        let der =
            PrivatePkcs8KeyDer::from_pem_slice(c.key_pem.as_bytes()).map_err(|_| ApnsError::Key)?;
        let key = EcdsaKeyPair::from_pkcs8(
            &ECDSA_P256_SHA256_FIXED_SIGNING,
            der.secret_pkcs8_der(),
            &rng,
        )
        .map_err(|_| ApnsError::Key)?;

        let roots = rustls::RootCertStore {
            roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
        };
        // The crate builds rustls with ring only. Its provider is marked
        // deprecated for lacking post-quantum key exchange, which Apple's
        // service doesn't offer either.
        #[allow(deprecated)]
        let provider = rustls::crypto::ring::default_provider();
        let tls = rustls::ClientConfig::builder_with_provider(Arc::new(provider))
            .with_safe_default_protocol_versions()
            .map_err(|_| ApnsError::Tls)?
            .with_root_certificates(roots)
            .with_no_client_auth();
        // HTTP/2 only: Apple's service speaks nothing else, and over plain
        // http:// (tests) that means prior knowledge.
        let connector = hyper_rustls::HttpsConnectorBuilder::new()
            .with_tls_config(tls)
            .https_or_http()
            .enable_http2()
            .build();
        let client = Client::builder(TokioExecutor::new())
            .http2_only(true)
            .build(connector);

        Ok(ApnsSender {
            key,
            key_id: c.key_id,
            team_id: c.team_id,
            topic: c.topic,
            base,
            refresh_every: c.refresh_every,
            rng,
            jwt: Mutex::new(None),
            client,
            log,
        })
    }

    /// The signing token to use now: the cached one while it is younger
    /// than `refresh_every`, else a new one.
    fn bearer(&self) -> Option<String> {
        let mut cached = self.jwt.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((jwt, made)) = cached.as_ref()
            && made.elapsed() < self.refresh_every
        {
            return Some(jwt.clone());
        }
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        let header = format!(r#"{{"alg":"ES256","kid":"{}"}}"#, self.key_id);
        let claims = format!(r#"{{"iss":"{}","iat":{now}}}"#, self.team_id);
        let signed = format!(
            "{}.{}",
            URL_SAFE_NO_PAD.encode(header),
            URL_SAFE_NO_PAD.encode(claims)
        );
        let sig = self.key.sign(&self.rng, signed.as_bytes()).ok()?;
        let jwt = format!("{signed}.{}", URL_SAFE_NO_PAD.encode(sig.as_ref()));
        *cached = Some((jwt.clone(), Instant::now()));
        Some(jwt)
    }

    fn forget_bearer(&self) {
        *self.jwt.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }

    fn log(&self, line: &str) {
        (self.log)(line);
    }

    async fn push(&self, n: &Notification) -> Outcome {
        let Some(jwt) = self.bearer() else {
            self.log("plutos-push: apns: could not sign a token");
            return Outcome::Busy;
        };
        let mut req = Request::post(format!("{}/3/device/{}", self.base, n.token.expose()))
            .header("authorization", format!("bearer {jwt}"));
        for (name, value) in payload::apns_headers(&self.topic, n.expires_at_unix) {
            req = req.header(name, value);
        }
        let Ok(req) = req.body(Full::new(Bytes::from_static(payload::APNS_BODY))) else {
            return Outcome::Busy;
        };
        let resp = match self.client.request(req).await {
            Ok(r) => r,
            Err(_) => {
                self.log("plutos-push: apns: no connection");
                return Outcome::Busy;
            }
        };
        let status = resp.status().as_u16();
        let body = Limited::new(resp.into_body(), 4096)
            .collect()
            .await
            .map(|b| b.to_bytes())
            .unwrap_or_default();
        let reason = serde_json::from_slice::<serde_json::Value>(&body)
            .ok()
            .and_then(|v| v.get("reason")?.as_str().map(str::to_string));
        let reason = reason.as_deref();
        if status != 200 {
            self.log(&format!("plutos-push: apns {status} {}", word(reason)));
        }
        if reason == Some("ExpiredProviderToken") {
            self.forget_bearer();
        }
        outcome(status, reason)
    }
}

impl Sender for ApnsSender {
    fn send<'a>(&'a self, n: &'a Notification) -> SendFuture<'a> {
        Box::pin(self.push(n))
    }
}

/// How an APNs answer maps to an outcome.
fn outcome(status: u16, reason: Option<&str>) -> Outcome {
    match (status, reason) {
        (200, _) => Outcome::Ok,
        (410, _) => Outcome::Gone,
        (400, Some("BadDeviceToken" | "DeviceTokenNotForTopic")) => Outcome::Gone,
        _ => Outcome::Busy,
    }
}

/// Apple's reason, if it is a plain word: safe to log.
fn word(reason: Option<&str>) -> &str {
    match reason {
        Some(r) if (1..=40).contains(&r.len()) && r.bytes().all(|b| b.is_ascii_alphabetic()) => r,
        Some(_) => "(unreadable reason)",
        None => "(no reason)",
    }
}

/// Apple's key and team ids: 10 ASCII letters and digits.
fn is_apple_id(s: &str) -> bool {
    s.len() == 10 && s.bytes().all(|b| b.is_ascii_alphanumeric())
}

/// A bundle id: dot-separated parts of ASCII letters, digits and hyphens.
fn is_bundle_id(s: &str) -> bool {
    (1..=155).contains(&s.len())
        && s.split('.')
            .all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-'))
}

/// An `https://` or `http://` address with a host and no path.
fn is_base(s: &str) -> bool {
    let Ok(uri) = s.parse::<hyper::Uri>() else {
        return false;
    };
    matches!(uri.scheme_str(), Some("https" | "http"))
        && uri.authority().is_some()
        && matches!(uri.path(), "" | "/")
        && uri.query().is_none()
}
