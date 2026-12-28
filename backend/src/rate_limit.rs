use std::collections::{HashMap, VecDeque};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use axum::http::HeaderMap;

const DEFAULT_MAX_TRACKED_KEYS: usize = 4096;
const X_FORWARDED_FOR_HEADER: &str = "x-forwarded-for";

/// Bounded in-memory sliding-window rate limiter safe for $0 Cloud Run instances.
#[derive(Debug)]
pub struct SlidingWindowLimiter {
    window: Duration,
    max_events: usize,
    max_keys: usize,
    buckets: Mutex<HashMap<String, VecDeque<Instant>>>,
}

impl SlidingWindowLimiter {
    pub fn new(window: Duration, max_events: usize) -> Self {
        Self::with_capacity(window, max_events, DEFAULT_MAX_TRACKED_KEYS)
    }

    pub fn with_capacity(window: Duration, max_events: usize, max_keys: usize) -> Self {
        Self {
            window,
            max_events: max_events.max(1),
            max_keys: max_keys.max(1),
            buckets: Mutex::new(HashMap::new()),
        }
    }

    /// Checks whether `key` is currently at or above the limit without recording a new event.
    /// Returns `Err(retry_after)` when limited.
    pub fn check_only(&self, key: &str, now: Instant) -> Result<(), Duration> {
        let mut map = self.buckets.lock().unwrap_or_else(|e| e.into_inner());
        let Some(queue) = map.get_mut(key) else {
            return Ok(());
        };

        prune_queue(queue, now, self.window);
        if queue.is_empty() {
            map.remove(key);
            return Ok(());
        }

        if queue.len() >= self.max_events {
            let retry_after = compute_retry_after(queue.front().copied(), now, self.window);
            return Err(retry_after);
        }

        Ok(())
    }

    /// Records a failure event for `key` while keeping both tracked keys and per-key queue bounded.
    pub fn record(&self, key: &str, now: Instant) {
        let mut map = self.buckets.lock().unwrap_or_else(|e| e.into_inner());
        if !map.contains_key(key) && map.len() >= self.max_keys {
            evict_stale_or_oldest(&mut map, now, self.window, self.max_keys);
        }

        let queue = map.entry(key.to_string()).or_default();
        prune_queue(queue, now, self.window);
        if queue.len() >= self.max_events {
            queue.pop_front();
        }
        queue.push_back(now);
    }

    /// Clears recorded events for `key` (e.g., after a successful passcode login).
    pub fn clear(&self, key: &str) {
        let mut map = self.buckets.lock().unwrap_or_else(|e| e.into_inner());
        map.remove(key);
    }

    /// Atomically checks the sliding window limit and records a request if allowed.
    /// Returns `Err(retry_after)` when the limit has been exceeded.
    pub fn check_and_record(&self, key: &str, now: Instant) -> Result<(), Duration> {
        let mut map = self.buckets.lock().unwrap_or_else(|e| e.into_inner());

        if let Some(queue) = map.get_mut(key) {
            prune_queue(queue, now, self.window);
            if queue.len() >= self.max_events {
                let retry_after = compute_retry_after(queue.front().copied(), now, self.window);
                return Err(retry_after);
            }
            queue.push_back(now);
            return Ok(());
        }

        if map.len() >= self.max_keys {
            evict_stale_or_oldest(&mut map, now, self.window, self.max_keys);
        }

        let mut queue = VecDeque::with_capacity(self.max_events.min(16));
        queue.push_back(now);
        map.insert(key.to_string(), queue);
        Ok(())
    }

    /// Returns the number of currently tracked keys (for tests/observability).
    pub fn tracked_keys(&self) -> usize {
        self.buckets.lock().unwrap_or_else(|e| e.into_inner()).len()
    }
}

/// Collection of route-specific rate limiters for Magician API endpoints.
#[derive(Debug)]
pub struct ApiRateLimiters {
    /// Strict failed-attempt lockout for auth failures: 5 failed attempts / 15 min per IP.
    pub login_failures: SlidingWindowLimiter,
    /// `POST /api/recipes/ingest`: 20 requests / 10 min per IP.
    pub recipe_ingest: SlidingWindowLimiter,
    /// Other `/api/recipes*` and `/api/auth/status` endpoints: 120 requests / min per IP.
    pub recipe_api: SlidingWindowLimiter,
}

impl Default for ApiRateLimiters {
    fn default() -> Self {
        Self {
            login_failures: SlidingWindowLimiter::new(Duration::from_secs(15 * 60), 5),
            recipe_ingest: SlidingWindowLimiter::new(Duration::from_secs(10 * 60), 20),
            recipe_api: SlidingWindowLimiter::new(Duration::from_secs(60), 120),
        }
    }
}

fn is_internal_proxy_ipv4(ip: Ipv4Addr) -> bool {
    let [a, b, _, _] = ip.octets();
    ip.is_private()
        || ip.is_loopback()
        || ip.is_link_local()
        || ip.is_unspecified()
        || (a == 100 && (64..=127).contains(&b))
}

fn is_internal_proxy_ipv6(ip: Ipv6Addr) -> bool {
    if let Some(mapped) = ip.to_ipv4_mapped() {
        return is_internal_proxy_ipv4(mapped);
    }
    let seg0 = ip.segments()[0];
    ip.is_loopback()
        || ip.is_unspecified()
        || (seg0 & 0xfe00) == 0xfc00
        || (seg0 & 0xffc0) == 0xfe80
}

fn is_internal_proxy_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_internal_proxy_ipv4(v4),
        IpAddr::V6(v6) => is_internal_proxy_ipv6(v6),
    }
}

fn parse_forwarded_ip(raw: &str) -> Option<IpAddr> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(ip) = trimmed.parse::<IpAddr>() {
        return Some(ip);
    }
    if let Ok(sock) = trimmed.parse::<SocketAddr>() {
        return Some(sock.ip());
    }
    let unbracketed = trimmed.trim_start_matches('[').trim_end_matches(']');
    unbracketed.parse::<IpAddr>().ok()
}

/// Extracts client IP safely from `X-Forwarded-For` headers (Cloud Run / reverse proxy) with
/// spoofing resistance: ignores non-IP tokens, selects the rightmost non-internal IP (skipping
/// trailing private/loopback/link-local proxy hops), falls back to the rightmost valid IP,
/// then `connect_ip`, then `"unknown"`.
pub fn extract_client_ip(headers: &HeaderMap, connect_ip: Option<IpAddr>) -> String {
    let mut parsed_ips = Vec::new();
    for header_val in headers.get_all(X_FORWARDED_FOR_HEADER) {
        if let Ok(raw_xff) = header_val.to_str() {
            for part in raw_xff.split(',') {
                if let Some(ip) = parse_forwarded_ip(part) {
                    parsed_ips.push(ip);
                }
            }
        }
    }

    if let Some(client_ip) = parsed_ips
        .iter()
        .rev()
        .find(|&&ip| !is_internal_proxy_ip(ip))
    {
        return client_ip.to_string();
    }

    if let Some(last_ip) = parsed_ips.last() {
        return last_ip.to_string();
    }

    if let Some(ip) = connect_ip {
        return ip.to_string();
    }

    "unknown".to_string()
}

/// Converts a retry duration into a positive integer number of seconds for `Retry-After`.
pub fn retry_after_seconds(delay: Duration) -> u64 {
    let secs = delay.as_secs();
    if delay.subsec_nanos() > 0 {
        secs.saturating_add(1).max(1)
    } else {
        secs.max(1)
    }
}

fn prune_queue(queue: &mut VecDeque<Instant>, now: Instant, window: Duration) {
    while let Some(&oldest) = queue.front() {
        if now.saturating_duration_since(oldest) >= window {
            queue.pop_front();
        } else {
            break;
        }
    }
}

fn compute_retry_after(oldest: Option<Instant>, now: Instant, window: Duration) -> Duration {
    match oldest {
        Some(ts) => {
            let elapsed = now.saturating_duration_since(ts);
            window.saturating_sub(elapsed).max(Duration::from_secs(1))
        }
        None => Duration::from_secs(1),
    }
}

fn evict_stale_or_oldest(
    map: &mut HashMap<String, VecDeque<Instant>>,
    now: Instant,
    window: Duration,
    max_keys: usize,
) {
    map.retain(|_, queue| {
        prune_queue(queue, now, window);
        !queue.is_empty()
    });

    while map.len() >= max_keys {
        let oldest_key = map
            .iter()
            .filter_map(|(k, q)| q.back().copied().map(|last| (k, last)))
            .min_by_key(|(_, last)| *last)
            .map(|(k, _)| k.clone());

        match oldest_key {
            Some(key) => {
                map.remove(&key);
            }
            None => break,
        }
    }
}
