//! A push request, checked field by field:
//! `{"v":1,"platform":"apns"|"fcm","token":"…","kind":"question","expires_in_secs":N}`.
//!
//! Anything else is refused with a fixed word ([`Refusal`]); nothing from the
//! request is ever echoed back or logged.

use std::fmt;

/// Which push network a phone uses.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Platform {
    /// Apple's push service (iPhone).
    Apns,
    /// Firebase Cloud Messaging (Android).
    Fcm,
}

impl Platform {
    /// The wire name: `apns` or `fcm`.
    pub fn as_str(self) -> &'static str {
        match self {
            Platform::Apns => "apns",
            Platform::Fcm => "fcm",
        }
    }
}

/// A phone's push token. It is an address, so it is never printed: `Debug`
/// hides it and there is no `Display`. Only a sender reads it, through
/// [`Token::expose`].
#[derive(Clone, PartialEq, Eq)]
pub struct Token(String);

impl Token {
    /// A token that looks right for `platform`: APNs, 64 to 200 hex digits;
    /// FCM, 32 to 512 of `A-Z a-z 0-9 - _ :`. Anything else (a path, a
    /// header, a quote) is refused, so a token is safe in a URL or JSON.
    ///
    /// Each token has one form, so the limits can't be dodged by spelling
    /// it differently: APNs hex is lowercased (Apple reads either case);
    /// FCM tokens are case-sensitive and kept exactly.
    pub fn new(platform: Platform, token: &str) -> Option<Token> {
        let ok = match platform {
            Platform::Apns => {
                (64..=200).contains(&token.len())
                    && token.len().is_multiple_of(2)
                    && token.bytes().all(|b| b.is_ascii_hexdigit())
            }
            Platform::Fcm => {
                (32..=512).contains(&token.len())
                    && token
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b':'))
            }
        };
        ok.then(|| match platform {
            Platform::Apns => Token(token.to_ascii_lowercase()),
            Platform::Fcm => Token(token.to_string()),
        })
    }

    /// The token itself, for the one place that sends it.
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for Token {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Token(hidden)")
    }
}

/// A request that passed every check.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PushRequest {
    pub platform: Platform,
    pub token: Token,
    /// Seconds the question stays valid, already capped.
    pub expires_in_secs: u32,
}

/// Why a request was refused: the `error` in a 400 answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    /// Not a JSON object.
    NotJson,
    /// A field this version does not know.
    UnknownField,
    /// One of the five fields is missing.
    MissingField,
    /// `v` is not 1.
    Version,
    /// `platform` is not `apns` or `fcm`.
    Platform,
    /// `kind` is not `question`.
    Kind,
    /// The token does not look like one for its platform.
    Token,
    /// `expires_in_secs` is not a whole number of seconds above 0.
    Expiry,
}

impl Refusal {
    /// The fixed word sent back.
    pub fn as_str(self) -> &'static str {
        match self {
            Refusal::NotJson => "not-json",
            Refusal::UnknownField => "unknown-field",
            Refusal::MissingField => "missing-field",
            Refusal::Version => "bad-version",
            Refusal::Platform => "bad-platform",
            Refusal::Kind => "bad-kind",
            Refusal::Token => "bad-token",
            Refusal::Expiry => "bad-expiry",
        }
    }
}

/// The five fields of version 1, and no others.
pub const FIELDS: [&str; 5] = ["v", "platform", "token", "kind", "expires_in_secs"];

/// Checks a request body. An expiry above `max_expiry_secs` is lowered to it.
pub fn parse(body: &[u8], max_expiry_secs: u32) -> Result<PushRequest, Refusal> {
    let Ok(serde_json::Value::Object(m)) = serde_json::from_slice(body) else {
        return Err(Refusal::NotJson);
    };
    if m.keys().any(|k| !FIELDS.contains(&k.as_str())) {
        return Err(Refusal::UnknownField);
    }
    let [v, platform, token, kind, secs] = FIELDS.map(|f| m.get(f));
    let (Some(v), Some(platform), Some(token), Some(kind), Some(secs)) =
        (v, platform, token, kind, secs)
    else {
        return Err(Refusal::MissingField);
    };
    if v.as_u64() != Some(1) {
        return Err(Refusal::Version);
    }
    let platform = match platform.as_str() {
        Some("apns") => Platform::Apns,
        Some("fcm") => Platform::Fcm,
        _ => return Err(Refusal::Platform),
    };
    if kind.as_str() != Some("question") {
        return Err(Refusal::Kind);
    }
    let token = token
        .as_str()
        .and_then(|t| Token::new(platform, t))
        .ok_or(Refusal::Token)?;
    let secs = secs.as_u64().filter(|&s| s > 0).ok_or(Refusal::Expiry)?;
    Ok(PushRequest {
        platform,
        token,
        expires_in_secs: secs.min(u64::from(max_expiry_secs)) as u32,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const APNS: &str = "a1b2c3d4e5f60718293a4b5c6d7e8f90a1b2c3d4e5f60718293a4b5c6d7e8f90";

    fn body(v: &str, platform: &str, token: &str, kind: &str, secs: &str) -> String {
        format!(
            r#"{{"v":{v},"platform":"{platform}","token":"{token}","kind":"{kind}","expires_in_secs":{secs}}}"#
        )
    }

    #[test]
    fn a_good_request_passes() {
        let r = parse(body("1", "apns", APNS, "question", "540").as_bytes(), 600).unwrap();
        assert_eq!(r.platform, Platform::Apns);
        assert_eq!(r.token.expose(), APNS);
        assert_eq!(r.expires_in_secs, 540);
    }

    #[test]
    fn expiry_is_capped_not_refused() {
        let r = parse(body("1", "apns", APNS, "question", "86400").as_bytes(), 600).unwrap();
        assert_eq!(r.expires_in_secs, 600);
        let r = parse(
            body("1", "apns", APNS, "question", "99999999999999").as_bytes(),
            600,
        )
        .unwrap();
        assert_eq!(r.expires_in_secs, 600);
    }

    #[test]
    fn each_bad_field_has_its_own_refusal() {
        let cases = [
            (b"not json".to_vec(), Refusal::NotJson),
            (b"[1,2]".to_vec(), Refusal::NotJson),
            (
                body("2", "apns", APNS, "question", "60").into_bytes(),
                Refusal::Version,
            ),
            (
                body("1.0", "apns", APNS, "question", "60").into_bytes(),
                Refusal::Version,
            ),
            (
                body("1", "web", APNS, "question", "60").into_bytes(),
                Refusal::Platform,
            ),
            (
                body("1", "apns", APNS, "finished", "60").into_bytes(),
                Refusal::Kind,
            ),
            (
                body("1", "apns", "../../x", "question", "60").into_bytes(),
                Refusal::Token,
            ),
            (
                body("1", "apns", APNS, "question", "0").into_bytes(),
                Refusal::Expiry,
            ),
            (
                body("1", "apns", APNS, "question", "-5").into_bytes(),
                Refusal::Expiry,
            ),
            (
                body("1", "apns", APNS, "question", "1.5").into_bytes(),
                Refusal::Expiry,
            ),
            (
                body("1", "apns", APNS, "question", "\"60\"").into_bytes(),
                Refusal::Expiry,
            ),
            (
                br#"{"v":1,"platform":"apns","kind":"question","expires_in_secs":60}"#.to_vec(),
                Refusal::MissingField,
            ),
        ];
        for (b, want) in cases {
            assert_eq!(
                parse(&b, 600).unwrap_err(),
                want,
                "{}",
                String::from_utf8_lossy(&b)
            );
        }
    }

    #[test]
    fn unknown_fields_are_refused() {
        let b = format!(
            r#"{{"v":1,"platform":"apns","token":"{APNS}","kind":"question","expires_in_secs":60,"text":"Delete 5 files?"}}"#
        );
        assert_eq!(parse(b.as_bytes(), 600).unwrap_err(), Refusal::UnknownField);
    }

    #[test]
    fn tokens_are_checked_per_platform() {
        assert!(Token::new(Platform::Apns, APNS).is_some());
        assert!(
            Token::new(Platform::Apns, &APNS[..62]).is_none(),
            "too short"
        );
        assert!(
            Token::new(Platform::Apns, &format!("{APNS}0")).is_none(),
            "odd length"
        );
        assert!(
            Token::new(Platform::Apns, &APNS.replace('a', "g")).is_none(),
            "not hex"
        );
        let fcm = format!("dTest-_:APA91b{}", "x".repeat(140));
        assert!(Token::new(Platform::Fcm, &fcm).is_some());
        assert!(Token::new(Platform::Fcm, "short").is_none());
        assert!(
            Token::new(Platform::Fcm, &format!("{fcm}\"")).is_none(),
            "quote"
        );
        assert!(
            Token::new(Platform::Fcm, &format!("{fcm}/x")).is_none(),
            "slash"
        );
        assert!(
            Token::new(Platform::Fcm, &"y".repeat(513)).is_none(),
            "too long"
        );
    }

    #[test]
    fn apns_tokens_have_one_form() {
        // Apple reads the hex in either case; the limits must too.
        let upper = APNS.to_uppercase();
        let t = Token::new(Platform::Apns, &upper).unwrap();
        assert_eq!(t.expose(), APNS);
        assert_eq!(t, Token::new(Platform::Apns, APNS).unwrap());
        let r = parse(body("1", "apns", &upper, "question", "60").as_bytes(), 600).unwrap();
        assert_eq!(r.token.expose(), APNS);
        // FCM tokens are case-sensitive (base64url): kept exactly.
        let fcm = format!("dTest-_:APA91b{}", "xY".repeat(70));
        assert_eq!(Token::new(Platform::Fcm, &fcm).unwrap().expose(), fcm);
    }

    #[test]
    fn a_token_is_never_printed() {
        let t = Token::new(Platform::Apns, APNS).unwrap();
        assert!(!format!("{t:?}").contains(APNS));
        assert!(
            !format!(
                "{:?}",
                parse(body("1", "apns", APNS, "question", "60").as_bytes(), 600)
            )
            .contains("a1b2c3")
        );
    }
}
