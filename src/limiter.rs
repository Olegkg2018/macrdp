//! Обмеження невдалих спроб входу: 5 невдач з однієї IP-адреси за 15 хвилин блокують її на решту вікна.
use std::collections::HashMap;
use std::net::IpAddr;
use std::time::{Duration, Instant};

pub struct AttemptLimiter {
    max: usize,
    window: Duration,
    fails: HashMap<IpAddr, Vec<Instant>>,
}

impl AttemptLimiter {
    pub fn new(max: usize, window: Duration) -> Self {
        Self { max, window, fails: HashMap::new() }
    }

    pub fn standard() -> Self {
        Self::new(5, Duration::from_secs(15 * 60))
    }

    fn prune(&mut self, ip: IpAddr, now: Instant) -> usize {
        let window = self.window;
        let v = self.fails.entry(ip).or_default();
        v.retain(|t| now.duration_since(*t) < window);
        let n = v.len();
        if n == 0 {
            self.fails.remove(&ip);
        }
        n
    }

    pub fn is_blocked_at(&mut self, ip: IpAddr, now: Instant) -> bool {
        self.prune(ip, now) >= self.max
    }

    pub fn is_blocked(&mut self, ip: IpAddr) -> bool {
        self.is_blocked_at(ip, Instant::now())
    }

    pub fn record_failure_at(&mut self, ip: IpAddr, now: Instant) {
        self.prune(ip, now);
        self.fails.entry(ip).or_default().push(now);
    }

    pub fn record_failure(&mut self, ip: IpAddr) {
        self.record_failure_at(ip, Instant::now())
    }

    pub fn record_success(&mut self, ip: IpAddr) {
        self.fails.remove(&ip);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ip(n: u8) -> IpAddr {
        IpAddr::from([10, 0, 0, n])
    }

    #[test]
    fn blocks_after_five_failures() {
        let mut l = AttemptLimiter::standard();
        let t0 = Instant::now();
        for i in 0..4 {
            l.record_failure_at(ip(1), t0 + Duration::from_secs(i));
            assert!(!l.is_blocked_at(ip(1), t0 + Duration::from_secs(i)));
        }
        l.record_failure_at(ip(1), t0 + Duration::from_secs(5));
        assert!(l.is_blocked_at(ip(1), t0 + Duration::from_secs(6)));
    }

    #[test]
    fn other_addresses_are_not_blocked() {
        let mut l = AttemptLimiter::standard();
        for _ in 0..5 {
            l.record_failure(ip(1));
        }
        assert!(l.is_blocked(ip(1)));
        assert!(!l.is_blocked(ip(2)));
    }

    #[test]
    fn block_expires_after_window() {
        let mut l = AttemptLimiter::standard();
        let t0 = Instant::now();
        for _ in 0..5 {
            l.record_failure_at(ip(1), t0);
        }
        assert!(l.is_blocked_at(ip(1), t0 + Duration::from_secs(14 * 60)));
        assert!(!l.is_blocked_at(ip(1), t0 + Duration::from_secs(15 * 60 + 1)));
    }

    #[test]
    fn success_resets_counter() {
        let mut l = AttemptLimiter::standard();
        for _ in 0..4 {
            l.record_failure(ip(1));
        }
        l.record_success(ip(1));
        l.record_failure(ip(1));
        assert!(!l.is_blocked(ip(1)));
    }
}
