//! Rate limits (design section 4). The computer decides when to push; this
//! service only enforces limits, and over any of them it answers `busy`.
//!
//! Each limit is a token bucket kept as one "next free" instant (GCRA), so
//! it needs no floating point and time is passed in. Tokens are kept only as
//! a keyed 64-bit hash, never as text. Nothing is stored on disk: a restart
//! loses only these counters.

use std::collections::HashMap;
use std::hash::{BuildHasher, RandomState};
use std::net::{IpAddr, Ipv6Addr};
use std::time::{Duration, Instant};

/// The limits. Defaults are the design's numbers.
#[derive(Debug, Clone)]
pub struct Limits {
    /// Per token: this many at once…
    pub token_burst: u32,
    /// …then one per this long…
    pub token_every: Duration,
    /// …and at most this many in a day.
    pub token_per_day: u32,
    /// Per caller address (IPv6 by /64): this many at once…
    pub addr_burst: u32,
    /// …then one per this long.
    pub addr_every: Duration,
    /// Everyone together: this many at once…
    pub global_burst: u32,
    /// …then one per this long. Well below Apple's and Google's limits.
    pub global_every: Duration,
    /// Most tokens, and most addresses, tracked at once; a new one beyond
    /// that is `busy` until old ones age out.
    pub max_tracked: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Limits {
            token_burst: 3,
            token_every: Duration::from_secs(60),
            token_per_day: 30,
            addr_burst: 60,
            addr_every: Duration::from_secs(1),
            global_burst: 100,
            global_every: Duration::from_millis(50),
            max_tracked: 100_000,
        }
    }
}

const DAY: Duration = Duration::from_secs(24 * 60 * 60);

#[allow(dead_code)]
struct TokenState {
    next: Instant,
    day_start: Instant,
    day_count: u32,
}

#[allow(dead_code)]
pub(crate) struct Limiter {
    limits: Limits,
    global: Instant,
    addrs: HashMap<IpAddr, Instant>,
    tokens: HashMap<u64, TokenState>,
    keys: RandomState,
    last_sweep: Instant,
}

#[allow(dead_code)]
impl Limiter {
    pub(crate) fn new(limits: Limits, now: Instant) -> Limiter {
        Limiter {
            limits,
            global: now,
            addrs: HashMap::new(),
            tokens: HashMap::new(),
            keys: RandomState::new(),
            last_sweep: now,
        }
    }

    /// True if one more push to `token` from `addr` at `now` fits every
    /// limit; it is then counted. A refused push counts against nothing.
    pub(crate) fn admit(&mut self, addr: IpAddr, token: &str, now: Instant) -> bool {
        let _ = (addr, token, now, DAY, &self.keys, Ipv6Addr::LOCALHOST);
        let _ = self.keys.hash_one(token);
        unimplemented!("tests first")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: IpAddr = IpAddr::V4(std::net::Ipv4Addr::new(192, 0, 2, 1));
    const B: IpAddr = IpAddr::V4(std::net::Ipv4Addr::new(192, 0, 2, 2));

    fn secs(s: u64) -> Duration {
        Duration::from_secs(s)
    }

    /// Only the limit under test is tight.
    fn loose() -> Limits {
        Limits {
            token_burst: 1000,
            token_every: Duration::from_millis(1),
            token_per_day: 1_000_000,
            addr_burst: 1000,
            addr_every: Duration::from_millis(1),
            global_burst: 1000,
            global_every: Duration::from_millis(1),
            max_tracked: 1000,
        }
    }

    #[test]
    fn per_token_three_at_once_then_one_a_minute() {
        let t0 = Instant::now();
        let mut l = Limiter::new(
            Limits {
                token_burst: 3,
                token_every: secs(60),
                ..loose()
            },
            t0,
        );
        assert!(l.admit(A, "t", t0));
        assert!(l.admit(A, "t", t0));
        assert!(l.admit(A, "t", t0));
        assert!(!l.admit(A, "t", t0), "a fourth at once");
        assert!(l.admit(A, "other", t0), "another token is separate");
        assert!(!l.admit(B, "t", t0), "another caller does not reset it");
        assert!(!l.admit(A, "t", t0 + secs(59)));
        assert!(l.admit(A, "t", t0 + secs(60)));
        assert!(!l.admit(A, "t", t0 + secs(61)));
        assert!(l.admit(A, "t", t0 + secs(120)));
    }

    #[test]
    fn per_token_thirty_a_day() {
        let t0 = Instant::now();
        let mut l = Limiter::new(
            Limits {
                token_burst: 3,
                token_every: secs(60),
                token_per_day: 30,
                ..loose()
            },
            t0,
        );
        let mut now = t0;
        let mut sent = 0;
        while now < t0 + secs(3 * 60 * 60) {
            if l.admit(A, "t", now) {
                sent += 1;
            }
            now += secs(60);
        }
        assert_eq!(sent, 30, "three hours at one a minute, capped at 30");
        assert!(!l.admit(A, "t", t0 + DAY - secs(1)));
        assert!(l.admit(A, "t", t0 + DAY), "a new day");
    }

    #[test]
    fn per_address_sixty_a_minute() {
        let t0 = Instant::now();
        let mut l = Limiter::new(
            Limits {
                addr_burst: 60,
                addr_every: secs(1),
                ..loose()
            },
            t0,
        );
        for i in 0..60 {
            assert!(l.admit(A, &format!("t{i}"), t0), "push {i}");
        }
        assert!(!l.admit(A, "t60", t0), "the 61st in the same instant");
        assert!(l.admit(B, "t60", t0), "another address is separate");
        assert!(l.admit(A, "t61", t0 + secs(1)), "one more a second later");
        assert!(!l.admit(A, "t62", t0 + secs(1)));
    }

    #[test]
    fn ipv6_callers_are_counted_by_their_64_prefix() {
        let t0 = Instant::now();
        let mut l = Limiter::new(
            Limits {
                addr_burst: 2,
                addr_every: secs(60),
                ..loose()
            },
            t0,
        );
        let one: IpAddr = "2001:db8:1:2::1".parse().unwrap();
        let same: IpAddr = "2001:db8:1:2:ffff::9".parse().unwrap();
        let other: IpAddr = "2001:db8:1:3::1".parse().unwrap();
        assert!(l.admit(one, "a", t0));
        assert!(l.admit(same, "b", t0));
        assert!(!l.admit(same, "c", t0), "same /64");
        assert!(l.admit(other, "d", t0));
    }

    #[test]
    fn the_global_cap() {
        let t0 = Instant::now();
        let mut l = Limiter::new(
            Limits {
                global_burst: 5,
                global_every: secs(1),
                ..loose()
            },
            t0,
        );
        for i in 0..5u8 {
            let addr = IpAddr::V4(std::net::Ipv4Addr::new(10, 0, 0, i));
            assert!(l.admit(addr, &format!("t{i}"), t0));
        }
        assert!(!l.admit(B, "fresh", t0));
        assert!(l.admit(B, "fresh", t0 + secs(1)));
    }

    #[test]
    fn a_refused_push_costs_nothing() {
        let t0 = Instant::now();
        let mut l = Limiter::new(
            Limits {
                token_burst: 1,
                token_every: secs(60),
                addr_burst: 2,
                addr_every: secs(60),
                ..loose()
            },
            t0,
        );
        assert!(l.admit(A, "t", t0));
        for _ in 0..10 {
            assert!(!l.admit(A, "t", t0), "token limit");
        }
        // The address limit was not spent by the refusals above.
        assert!(l.admit(A, "u", t0));
    }

    #[test]
    fn tracking_is_bounded_and_ages_out() {
        let t0 = Instant::now();
        let mut l = Limiter::new(
            Limits {
                max_tracked: 3,
                token_burst: 1,
                token_every: secs(60),
                ..loose()
            },
            t0,
        );
        assert!(l.admit(A, "a", t0));
        assert!(l.admit(A, "b", t0));
        assert!(l.admit(A, "c", t0));
        assert!(!l.admit(A, "d", t0), "a fourth token is not tracked");
        // A day later the old tokens are forgotten and room is free again.
        assert!(l.admit(A, "d", t0 + DAY + secs(61)));
        assert!(l.tokens.len() <= 3);
    }
}
