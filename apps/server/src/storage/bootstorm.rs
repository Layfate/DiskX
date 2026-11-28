//! BootStorm: bounded, fair admission of system-disk boots.
//!
//! When many clients power on at once, every one of them reads its boot path
//! (loader, kernel, drivers, registry) in the same minute. Admitting all of
//! them at once makes every boot slow; admitting them in bounded waves keeps
//! each admitted boot fast and the total time to "everyone booted" lower.
//!
//! A client is *booting* from the moment its script is served until
//! `boot_window_seconds` later. At most `max_booting` clients boot at a time.
//! Clients beyond that get a retry script and wait in order of their first
//! request: a client keeps its place across retries, and a free slot goes to
//! the longest-waiting client that asks. A waiting client that stops asking
//! (powered off, booted elsewhere) loses its place after a few retry periods.
//!
//! Separately, at most `max_provisioning` boots prepare storage (create or
//! replace a private volume, re-create an export) at the same time.

use std::collections::{HashMap, VecDeque};
use std::sync::Mutex;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tokio::time::Instant;
use uuid::Uuid;

/// `[storage.bootstorm]`.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BootstormConfig {
    /// Clients allowed in their boot window at once. 0 turns admission off.
    #[serde(default = "default_max_booting")]
    pub max_booting: usize,
    /// How long after its script is served a client counts as booting.
    #[serde(default = "default_window")]
    pub boot_window_seconds: u64,
    /// Boots preparing storage at the same time.
    #[serde(default = "default_max_provisioning")]
    pub max_provisioning: usize,
    /// Base delay a deferred client waits before asking again. Each client
    /// adds a fixed per-MAC jitter of up to half of this.
    #[serde(default = "default_retry")]
    pub retry_seconds: u32,
}

impl Default for BootstormConfig {
    fn default() -> Self {
        Self {
            max_booting: default_max_booting(),
            boot_window_seconds: default_window(),
            max_provisioning: default_max_provisioning(),
            retry_seconds: default_retry(),
        }
    }
}

fn default_max_booting() -> usize {
    16
}
fn default_window() -> u64 {
    120
}
fn default_max_provisioning() -> usize {
    4
}
fn default_retry() -> u32 {
    10
}

impl BootstormConfig {
    pub fn validate(&self) -> Result<(), &'static str> {
        if self.max_booting > 10_000 {
            return Err("storage.bootstorm.max_booting must be at most 10000 (0 disables)");
        }
        if !(10..=3600).contains(&self.boot_window_seconds) {
            return Err("storage.bootstorm.boot_window_seconds must be 10 to 3600");
        }
        if !(1..=64).contains(&self.max_provisioning) {
            return Err("storage.bootstorm.max_provisioning must be 1 to 64");
        }
        if !(2..=300).contains(&self.retry_seconds) {
            return Err("storage.bootstorm.retry_seconds must be 2 to 300");
        }
        Ok(())
    }
}

/// The scheduler's answer for one script request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Admission {
    Admit,
    /// Ask again after `retry_after` seconds. `position` is 0-based.
    Defer {
        position: usize,
        waiting: usize,
        booting: usize,
        retry_after: u32,
    },
}

struct Waiter {
    client: Uuid,
    first_asked: Instant,
    last_asked: Instant,
}

#[derive(Default)]
struct State {
    booting: HashMap<Uuid, Instant>,
    waiting: VecDeque<Waiter>,
    admitted_total: u64,
    deferred_total: u64,
    expired_waiters_total: u64,
    /// Time from first request to admission, for admitted clients that had to
    /// wait at all, plus zeros for those admitted at once.
    waits: Samples,
}

/// A bounded ring of recent samples, for percentiles.
#[derive(Default)]
pub struct Samples {
    values: VecDeque<u64>,
}

const SAMPLES: usize = 2048;

impl Samples {
    pub fn push(&mut self, v: u64) {
        if self.values.len() == SAMPLES {
            self.values.pop_front();
        }
        self.values.push_back(v);
    }

    pub fn summary(&self) -> Percentiles {
        let mut sorted: Vec<u64> = self.values.iter().copied().collect();
        sorted.sort_unstable();
        let at = |q: f64| -> Option<u64> {
            if sorted.is_empty() {
                return None;
            }
            let rank = ((q * sorted.len() as f64).ceil() as usize).clamp(1, sorted.len());
            Some(sorted[rank - 1])
        };
        Percentiles {
            count: sorted.len(),
            p50: at(0.50),
            p95: at(0.95),
            p99: at(0.99),
            max: sorted.last().copied(),
        }
    }
}

/// Nearest-rank percentiles over the recent samples, in milliseconds.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Percentiles {
    pub count: usize,
    pub p50: Option<u64>,
    pub p95: Option<u64>,
    pub p99: Option<u64>,
    pub max: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BootstormStatus {
    pub max_booting: usize,
    pub boot_window_seconds: u64,
    pub max_provisioning: usize,
    pub booting: usize,
    /// Waiting clients, longest-waiting first.
    pub waiting: Vec<Uuid>,
    pub admitted_total: u64,
    pub deferred_total: u64,
    pub expired_waiters_total: u64,
    pub wait_ms: Percentiles,
}

pub struct Scheduler {
    config: BootstormConfig,
    state: Mutex<State>,
}

/// Per-MAC jitter in `0..=retry/2` seconds, so deferred clients that powered
/// on together do not all ask again in the same second.
pub fn jitter(mac: &str, retry: u32) -> u32 {
    let h = mac.bytes().fold(0x811c_9dc5u32, |h, b| {
        (h ^ u32::from(b)).wrapping_mul(0x0100_0193)
    });
    h % (retry / 2 + 1)
}

impl Scheduler {
    pub fn new(config: BootstormConfig) -> Self {
        Self {
            config,
            state: Mutex::new(State::default()),
        }
    }

    pub fn config(&self) -> &BootstormConfig {
        &self.config
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn window(&self) -> Duration {
        Duration::from_secs(self.config.boot_window_seconds)
    }

    /// How long a waiter may stay silent before it loses its place.
    fn patience(&self) -> Duration {
        Duration::from_secs(u64::from(self.config.retry_seconds) * 3 + 5)
    }

    fn expire(&self, s: &mut State, now: Instant) {
        s.booting.retain(|_, until| *until > now);
        let patience = self.patience();
        let before = s.waiting.len();
        s.waiting
            .retain(|w| now.duration_since(w.last_asked) <= patience);
        s.expired_waiters_total += (before - s.waiting.len()) as u64;
    }

    /// Decides whether `client` may boot now.
    pub fn request(&self, client: Uuid, mac: &str) -> Admission {
        let now = Instant::now();
        let mut s = self.lock();
        self.expire(&mut s, now);
        if self.config.max_booting == 0 || s.booting.contains_key(&client) {
            // Unbounded, or a repeat request inside the same boot.
            if !s.booting.contains_key(&client) {
                s.admitted_total += 1;
                s.waits.push(0);
            }
            s.booting.insert(client, now + self.window());
            return Admission::Admit;
        }
        let position = match s.waiting.iter().position(|w| w.client == client) {
            Some(i) => {
                s.waiting[i].last_asked = now;
                i
            }
            None => {
                s.waiting.push_back(Waiter {
                    client,
                    first_asked: now,
                    last_asked: now,
                });
                s.waiting.len() - 1
            }
        };
        let free = self.config.max_booting.saturating_sub(s.booting.len());
        if position < free {
            let w = s.waiting.remove(position).expect("present");
            let waited = now.duration_since(w.first_asked);
            s.waits
                .push(u64::try_from(waited.as_millis()).unwrap_or(u64::MAX));
            s.admitted_total += 1;
            s.booting.insert(client, now + self.window());
            return Admission::Admit;
        }
        s.deferred_total += 1;
        Admission::Defer {
            position,
            waiting: s.waiting.len(),
            booting: s.booting.len(),
            retry_after: self.config.retry_seconds + jitter(mac, self.config.retry_seconds),
        }
    }

    /// Ends a client's boot window early: its boot failed before using
    /// storage, so its slot is free for the next client.
    pub fn release(&self, client: Uuid) {
        self.lock().booting.remove(&client);
    }

    pub fn status(&self) -> BootstormStatus {
        let mut s = self.lock();
        self.expire(&mut s, Instant::now());
        BootstormStatus {
            max_booting: self.config.max_booting,
            boot_window_seconds: self.config.boot_window_seconds,
            max_provisioning: self.config.max_provisioning,
            booting: s.booting.len(),
            waiting: s.waiting.iter().map(|w| w.client).collect(),
            admitted_total: s.admitted_total,
            deferred_total: s.deferred_total,
            expired_waiters_total: s.expired_waiters_total,
            wait_ms: s.waits.summary(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sched(max: usize) -> Scheduler {
        Scheduler::new(BootstormConfig {
            max_booting: max,
            boot_window_seconds: 60,
            max_provisioning: 2,
            retry_seconds: 10,
        })
    }

    fn ids(n: usize) -> Vec<Uuid> {
        (0..n).map(|_| Uuid::new_v4()).collect()
    }

    #[tokio::test(start_paused = true)]
    async fn bounded_and_first_come_first_served() {
        let s = sched(2);
        let c = ids(4);
        assert_eq!(s.request(c[0], "a"), Admission::Admit);
        assert_eq!(s.request(c[1], "b"), Admission::Admit);
        assert!(matches!(
            s.request(c[2], "c"),
            Admission::Defer { position: 0, .. }
        ));
        assert!(matches!(
            s.request(c[3], "d"),
            Admission::Defer { position: 1, .. }
        ));
        // A repeat request inside the same boot is not a second slot.
        assert_eq!(s.request(c[0], "a"), Admission::Admit);
        assert_eq!(s.status().booting, 2);

        // One slot frees: the client behind cannot take it ahead of c[2].
        s.release(c[0]);
        assert!(matches!(
            s.request(c[3], "d"),
            Admission::Defer { position: 1, .. }
        ));
        assert_eq!(s.request(c[2], "c"), Admission::Admit);
        assert!(matches!(
            s.request(c[3], "d"),
            Admission::Defer { position: 0, .. }
        ));

        // The waiter keeps asking every 10 s; it gets in when the windows of
        // c[1] and c[2] (both opened at t=0) end at t=60.
        for _ in 0..5 {
            tokio::time::advance(Duration::from_secs(10)).await;
            assert!(matches!(s.request(c[3], "d"), Admission::Defer { .. }));
        }
        tokio::time::advance(Duration::from_secs(10)).await;
        assert_eq!(s.request(c[3], "d"), Admission::Admit);
        let st = s.status();
        assert_eq!((st.booting, st.waiting.len(), st.admitted_total), (1, 0, 4));
        assert_eq!(st.deferred_total, 9);
        assert_eq!(st.expired_waiters_total, 0);
        assert_eq!(st.wait_ms.count, 4);
        assert_eq!(st.wait_ms.max, Some(60_000));
    }

    #[tokio::test(start_paused = true)]
    async fn silent_waiters_lose_their_place() {
        let s = sched(1);
        let c = ids(3);
        assert_eq!(s.request(c[0], "a"), Admission::Admit);
        assert!(matches!(
            s.request(c[1], "b"),
            Admission::Defer { position: 0, .. }
        ));
        assert!(matches!(
            s.request(c[2], "c"),
            Admission::Defer { position: 1, .. }
        ));
        // c[1] stops asking; c[2] keeps asking.
        for _ in 0..4 {
            tokio::time::advance(Duration::from_secs(10)).await;
            s.request(c[2], "c");
        }
        assert_eq!(s.status().waiting, vec![c[2]]);
        assert_eq!(s.status().expired_waiters_total, 1);
        tokio::time::advance(Duration::from_secs(30)).await;
        assert_eq!(s.request(c[2], "c"), Admission::Admit);
    }

    #[tokio::test(start_paused = true)]
    async fn zero_means_unbounded() {
        let s = sched(0);
        for c in ids(50) {
            assert_eq!(s.request(c, "x"), Admission::Admit);
        }
        assert_eq!(s.status().deferred_total, 0);
    }

    #[test]
    fn jitter_is_bounded_and_stable() {
        for mac in [
            "52:54:00:00:00:01",
            "52:54:00:00:00:02",
            "aa:bb:cc:dd:ee:ff",
        ] {
            let j = jitter(mac, 10);
            assert!(j <= 5);
            assert_eq!(j, jitter(mac, 10));
        }
        let spread: std::collections::HashSet<u32> = (0..64)
            .map(|i| jitter(&format!("52:54:00:00:00:{i:02x}"), 10))
            .collect();
        assert!(spread.len() > 3, "jitter spreads clients: {spread:?}");
    }

    #[test]
    fn percentiles() {
        let mut p = Samples::default();
        assert_eq!(p.summary().p50, None);
        for v in 1..=100 {
            p.push(v);
        }
        let s = p.summary();
        assert_eq!(
            (s.p50, s.p95, s.p99, s.max),
            (Some(50), Some(95), Some(99), Some(100))
        );
        for v in 0..3000 {
            p.push(v);
        }
        assert_eq!(p.summary().count, SAMPLES);
    }
}
