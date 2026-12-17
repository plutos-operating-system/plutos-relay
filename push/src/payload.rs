//! The exact bytes a push carries. The push service builds the whole
//! message; the computer only picks the kind and how long it stays valid.
//!
//! The words live in the phone app: a push holds key names
//! (`PUSH_Q_TITLE`, `push_q_body`, …), never text, and no question id,
//! computer name or count. One collapse id (`q`), so several questions
//! show as one notification.

use crate::Token;

/// The app the store build answers to.
pub const APNS_TOPIC: &str = "org.plutos.phone";

/// The APNs body, the same for every push.
pub const APNS_BODY: &[u8] = br#"{"aps":{"alert":{"title-loc-key":"PUSH_Q_TITLE","loc-key":"PUSH_Q_BODY"},"sound":"default","interruption-level":"time-sensitive","thread-id":"q"}}"#;

/// The APNs headers: an alert, sent now, to `topic`, dropped by Apple at
/// `expires_at_unix` (seconds since 1970) if not yet delivered.
pub fn apns_headers(topic: &str, expires_at_unix: u64) -> Vec<(&'static str, String)> {
    let _ = (topic, expires_at_unix);
    unimplemented!("tests first")
}

/// The FCM v1 `messages:send` body for `token`, dropped after `ttl_secs`
/// if not yet delivered.
pub fn fcm_body(token: &Token, ttl_secs: u32) -> Vec<u8> {
    let _ = (token, ttl_secs);
    unimplemented!("tests first")
}
