//! Request limits: per-address token buckets.
//!
//! Used for failed admin authentication (to slow token guessing), for the
//! boot listener (to keep a flood of boot requests from turning into
//! catalog writes), and for the agent listener.

use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Mutex;
use std::time::Instant;

use axum::extract::{ConnectInfo, Request};
use axum::http::{header, HeaderValue, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};

const MAX_TRACKED: usize = 16_384;

#[derive(Debug, Clone, Copy)]
struct Bucket {
    tokens: f64,
    at: Instant,
}

/// Token buckets keyed by client address: `burst` requests at once,
/// refilled at `per_second`.
#[derive(Debug)]
pub struct Limiter {
    per_second: f64,
    burst: f64,
    buckets: Mutex<HashMap<IpAddr, Bucket>>,
}

impl Limiter {
    pub fn new(per_second: f64, burst: u32) -> Self {
        Self {
            per_second,
            burst: f64::from(burst),
            buckets: Mutex::new(HashMap::new()),
        }
    }

    fn refill(&self, b: &mut Bucket, now: Instant) {
        let elapsed = now.duration_since(b.at).as_secs_f64();
        b.tokens = (b.tokens + elapsed * self.per_second).min(self.burst);
        b.at = now;
    }

    /// Takes one token for `ip`. `Err(seconds)`: none left; try again then.
    pub fn take(&self, ip: IpAddr) -> Result<(), u64> {
        self.take_at(ip, Instant::now())
    }

    fn take_at(&self, ip: IpAddr, now: Instant) -> Result<(), u64> {
        let mut map = self.buckets.lock().unwrap_or_else(|e| e.into_inner());
        if map.len() >= MAX_TRACKED && !map.contains_key(&ip) {
            // Forget addresses whose buckets have refilled.
            map.retain(|_, b| {
                let elapsed = now.duration_since(b.at).as_secs_f64();
                b.tokens + elapsed * self.per_second < self.burst
            });
        }
        let b = map.entry(ip).or_insert(Bucket {
            tokens: self.burst,
            at: now,
        });
        self.refill(b, now);
        if b.tokens >= 1.0 {
            b.tokens -= 1.0;
            Ok(())
        } else {
            Err(((1.0 - b.tokens) / self.per_second).ceil().max(1.0) as u64)
        }
    }

    /// Whether `ip` has any token left, without taking one.
    pub fn exhausted(&self, ip: IpAddr) -> Option<u64> {
        let now = Instant::now();
        let mut map = self.buckets.lock().unwrap_or_else(|e| e.into_inner());
        let b = map.get_mut(&ip)?;
        self.refill(b, now);
        (b.tokens < 1.0).then(|| ((1.0 - b.tokens) / self.per_second).ceil().max(1.0) as u64)
    }
}

/// The peer address of a request, when the listener recorded it (every
/// real listener does; routers driven directly in tests do not).
pub fn peer(request: &Request) -> Option<IpAddr> {
    request
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|c| c.0.ip())
}

/// [`peer`], or the unspecified address.
pub fn peer_ip(request: &Request) -> IpAddr {
    peer(request).unwrap_or(IpAddr::V4(Ipv4Addr::UNSPECIFIED))
}

pub fn too_many(retry_after: u64) -> Response {
    let mut response = (
        StatusCode::TOO_MANY_REQUESTS,
        axum::Json(serde_json::json!({
            "error": { "code": "rate_limited", "message": "too many requests; slow down" }
        })),
    )
        .into_response();
    if let Ok(v) = HeaderValue::from_str(&retry_after.to_string()) {
        response.headers_mut().insert(header::RETRY_AFTER, v);
    }
    response
}

/// Middleware: one token per request from the peer's address.
pub async fn per_peer(
    axum::extract::State(limiter): axum::extract::State<std::sync::Arc<Limiter>>,
    request: Request,
    next: Next,
) -> Response {
    match limiter.take(peer_ip(&request)) {
        Ok(()) => next.run(request).await,
        Err(retry) => {
            tracing::warn!(peer = %peer_ip(&request), path = %request.uri().path(), "rate limited");
            too_many(retry)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn bursts_then_refills() {
        let l = Limiter::new(2.0, 3);
        let ip: IpAddr = "192.0.2.1".parse().unwrap();
        let other: IpAddr = "192.0.2.2".parse().unwrap();
        let t0 = Instant::now();
        for _ in 0..3 {
            assert!(l.take_at(ip, t0).is_ok());
        }
        assert_eq!(l.take_at(ip, t0), Err(1));
        assert!(l.take_at(other, t0).is_ok(), "addresses are independent");
        assert!(l.take_at(ip, t0 + Duration::from_millis(600)).is_ok());
        assert!(l.take_at(ip, t0 + Duration::from_millis(600)).is_err());
    }
}
