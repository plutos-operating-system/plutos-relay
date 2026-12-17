//! Rate limits (design section 4). The computer decides when to push; this
//! service only enforces limits, and over any of them it answers `busy`.
//!
//! Each limit is a token bucket kept as one "next free" instant (GCRA), so
//! it needs no floating point and time is passed in. Tokens are kept only as
//! a keyed 64-bit hash, never as text. Nothing is stored on disk: a restart
//! loses only these counters.
//!
//! Per caller address and per caller network limits keep a few callers from
//! using up the global cap: with the defaults, starving everyone takes 200
//! addresses (IPv6: /64s) spread over at least 50 networks (/24s or /48s),
//! each sending as fast as it is allowed.
//!
//! The tables are bounded. Only entries not yet back at rest can fill one,
//! and at the global cap they stay far below the bound (a test checks the
//! defaults). When a table is full anyway, entries at rest are dropped
//! before anyone is refused; for tokens that forgets their day count.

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
    /// Per caller network (IPv4 /24, IPv6 /48): this many at once…
    pub net_burst: u32,
    /// …then one per this long.
    pub net_every: Duration,
    /// Everyone together: this many at once…
    pub global_burst: u32,
    /// …then one per this long. Well below what Apple and Firebase accept.
    pub global_every: Duration,
    /// Most tokens, addresses and networks tracked at once (each). A new
    /// one beyond that is `busy` unless an entry at rest can be dropped.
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
            net_burst: 120,
            net_every: Duration::from_millis(250),
            global_burst: 1000,
            global_every: Duration::from_millis(5),
            max_tracked: 100_000,
        }
    }
}

const DAY: Duration = Duration::from_secs(24 * 60 * 60);

struct TokenState {
    next: Instant,
    day_start: Instant,
    day_count: u32,
}

pub(crate) struct Limiter {
    limits: Limits,
    global: Instant,
    addrs: HashMap<IpAddr, Instant>,
    nets: HashMap<IpAddr, Instant>,
    tokens: HashMap<u64, TokenState>,
    keys: RandomState,
    last_sweep: Instant,
}

impl Limiter {
    pub(crate) fn new(limits: Limits, now: Instant) -> Limiter {
        Limiter {
            limits,
            global: now,
            addrs: HashMap::new(),
            nets: HashMap::new(),
            tokens: HashMap::new(),
            keys: RandomState::new(),
            last_sweep: now,
        }
    }

    /// True if one more push to `token` from `addr` at `now` fits every
    /// limit; it is then counted. A refused push counts against nothing.
    pub(crate) fn admit(&mut self, addr: IpAddr, token: &str, now: Instant) -> bool {
        self.sweep(now);
        let l = &self.limits;
        let Some(global) = next(self.global, now, l.global_every, l.global_burst) else {
            return false;
        };
        let net = prefix(addr, 24, 48);
        let Some(net_next) = bucket(&mut self.nets, net, now, l.max_tracked)
            .and_then(|t| next(t, now, l.net_every, l.net_burst))
        else {
            return false;
        };
        let addr = prefix(addr, 32, 64);
        let Some(addr_next) = bucket(&mut self.addrs, addr, now, l.max_tracked)
            .and_then(|t| next(t, now, l.addr_every, l.addr_burst))
        else {
            return false;
        };
        let key = self.keys.hash_one(token);
        let known = self
            .tokens
            .get(&key)
            .map(|s| (s.next, s.day_start, s.day_count));
        let (token_next, day_start, day_count) = match known {
            Some((t, start, _)) if now.saturating_duration_since(start) >= DAY => (t, now, 0),
            Some(state) => state,
            None => {
                if self.tokens.len() >= l.max_tracked {
                    self.tokens.retain(|_, s| s.next > now);
                }
                if self.tokens.len() >= l.max_tracked {
                    return false;
                }
                (now, now, 0)
            }
        };
        if day_count >= l.token_per_day {
            return false;
        }
        let Some(token_next) = next(token_next, now, l.token_every, l.token_burst) else {
            return false;
        };
        self.global = global;
        self.nets.insert(net, net_next);
        self.addrs.insert(addr, addr_next);
        self.tokens.insert(
            key,
            TokenState {
                next: token_next,
                day_start,
                day_count: day_count + 1,
            },
        );
        true
    }

    /// At most once a minute, forgets callers and tokens back at rest.
    fn sweep(&mut self, now: Instant) {
        if now.saturating_duration_since(self.last_sweep) < Duration::from_secs(60) {
            return;
        }
        self.last_sweep = now;
        self.addrs.retain(|_, next| *next > now);
        self.nets.retain(|_, next| *next > now);
        self.tokens
            .retain(|_, s| s.next > now || now.saturating_duration_since(s.day_start) < DAY);
    }
}

/// `key`'s bucket in `table`, or a fresh one. `None` if the table is full
/// even after dropping the entries at rest.
fn bucket(
    table: &mut HashMap<IpAddr, Instant>,
    key: IpAddr,
    now: Instant,
    max: usize,
) -> Option<Instant> {
    if let Some(&t) = table.get(&key) {
        return Some(t);
    }
    if table.len() >= max {
        table.retain(|_, next| *next > now);
    }
    (table.len() < max).then_some(now)
}

/// One bucket step: `free` is when the bucket is next full ("theoretical
/// arrival time"). One more fits if that is at most `burst - 1` steps
/// ahead; the answer is the new `free`.
fn next(free: Instant, now: Instant, every: Duration, burst: u32) -> Option<Instant> {
    let free = free.max(now);
    if free.saturating_duration_since(now) <= every * burst.saturating_sub(1) {
        Some(free + every)
    } else {
        None
    }
}

/// The first `v4` or `v6` bits of an address: a caller is counted by its
/// address (IPv6: /64, which one home or server holds) and by its network
/// (/24, /48). An IPv4-mapped IPv6 address counts as IPv4.
fn prefix(addr: IpAddr, v4: u32, v6: u32) -> IpAddr {
    let v6_addr = match addr {
        IpAddr::V4(a) => {
            let mask = u32::MAX.checked_shl(32 - v4).unwrap_or(0);
            return IpAddr::V4((u32::from(a) & mask).into());
        }
        IpAddr::V6(a) => match a.to_ipv4_mapped() {
            Some(m) => return prefix(IpAddr::V4(m), v4, v6),
            None => a,
        },
    };
    let mask = u128::MAX.checked_shl(128 - v6).unwrap_or(0);
    IpAddr::V6(Ipv6Addr::from(u128::from(v6_addr) & mask))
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
            net_burst: 1000,
            net_every: Duration::from_millis(1),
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
    fn a_flooded_token_table_still_lets_a_new_phone_through() {
        let t0 = Instant::now();
        let mut l = Limiter::new(
            Limits {
                max_tracked: 100,
                token_burst: 1,
                token_every: secs(60),
                ..loose()
            },
            t0,
        );
        for i in 0..100 {
            assert!(l.admit(A, &format!("flood{i}"), t0));
        }
        assert!(!l.admit(A, "new-phone", t0), "every tracked token is busy");
        // A minute on, the flood's buckets are back at rest, though their
        // day is not over: a new phone is let in all the same.
        assert!(l.admit(A, "new-phone", t0 + secs(60)));
        assert!(l.tokens.len() <= 100);
    }

    #[test]
    fn the_default_tables_outlast_the_global_rate() {
        let l = Limits::default();
        // An entry is back at rest at most `burst × every` after its last
        // push, and only entries not at rest can fill a table. Even at the
        // global cap, they stay far below `max_tracked`.
        let most = |every: Duration, burst: u32| {
            let window = every * burst;
            u128::from(l.global_burst) + window.as_nanos() / l.global_every.as_nanos()
        };
        for (what, n) in [
            ("tokens", most(l.token_every, l.token_burst)),
            ("addresses", most(l.addr_every, l.addr_burst)),
            ("networks", most(l.net_every, l.net_burst)),
        ] {
            assert!(n * 2 < l.max_tracked as u128, "{what}: {n}");
        }
    }

    #[test]
    fn per_network_limit() {
        let t0 = Instant::now();
        let mut l = Limiter::new(
            Limits {
                net_burst: 3,
                net_every: secs(60),
                ..loose()
            },
            t0,
        );
        for (i, a) in ["192.0.2.1", "192.0.2.2", "192.0.2.3"].iter().enumerate() {
            assert!(l.admit(a.parse().unwrap(), &format!("t{i}"), t0));
        }
        assert!(!l.admit("192.0.2.4".parse().unwrap(), "t3", t0), "same /24");
        assert!(l.admit("198.51.100.1".parse().unwrap(), "t4", t0));
        for (i, a) in ["2001:db8:1:1::1", "2001:db8:1:2::1", "2001:db8:1:3::1"]
            .iter()
            .enumerate()
        {
            assert!(l.admit(a.parse().unwrap(), &format!("v{i}"), t0));
        }
        assert!(
            !l.admit("2001:db8:1:4::1".parse().unwrap(), "v3", t0),
            "same /48"
        );
        assert!(l.admit("2001:db8:2::1".parse().unwrap(), "v4", t0));
    }

    #[test]
    fn a_handful_of_callers_cannot_use_up_the_global_cap() {
        // Defaults. Twenty callers in twenty networks, each trying ten
        // times a second for a minute with fresh tokens. Someone else,
        // asking in the same instant as their last try, still gets through.
        let t0 = Instant::now();
        let mut l = Limiter::new(Limits::default(), t0);
        let mut now = t0;
        for step in 0..600 {
            now += Duration::from_millis(100);
            for i in 0..20u8 {
                let from = IpAddr::V4(std::net::Ipv4Addr::new(10, i, 0, 1));
                l.admit(from, &format!("{i}-{step}"), now);
            }
        }
        assert!(l.admit(B, "someone-else", now));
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
