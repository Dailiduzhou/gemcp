use std::{
    collections::HashMap,
    net::IpAddr,
    sync::Mutex,
    time::{Duration, Instant},
};

use actix_web::{
    Error, HttpResponse,
    body::BoxBody,
    dev::{ServiceRequest, ServiceResponse},
    middleware::Next,
    web::Data,
};
use serde_json::json;

const WINDOW: Duration = Duration::from_secs(60);
const MAX_CLIENTS: usize = 10_000;

// The reverse proxy must overwrite X-Forwarded-For and prevent direct public access.
pub fn client_address(req: &ServiceRequest) -> Option<IpAddr> {
    req.headers()
        .get("x-forwarded-for")
        .and_then(|value| value.to_str().ok())
        .and_then(|list| list.split(',').next()?.trim().parse().ok())
        .or_else(|| req.peer_addr().map(|addr| addr.ip()))
}

struct Window {
    end: Instant,
    count: u32,
}

pub struct RateLimiter {
    limit: u32,
    // None is one shared bucket for unknown clients.
    windows: Mutex<HashMap<Option<IpAddr>, Window>>,
}

impl RateLimiter {
    pub fn new(limit: u32) -> Self {
        Self {
            limit,
            windows: Mutex::new(HashMap::new()),
        }
    }

    fn retry_after(&self, client: Option<IpAddr>, now: Instant) -> Option<u64> {
        let mut windows = self.windows.lock().unwrap_or_else(|e| e.into_inner());
        if windows.len() >= MAX_CLIENTS && !windows.contains_key(&client) {
            windows.retain(|_, w| w.end > now);
            if windows.len() >= MAX_CLIENTS
                && let Some(key) = windows.keys().next().copied()
            {
                windows.remove(&key);
            }
        }
        let fresh = || Window {
            end: now + WINDOW,
            count: 0,
        };
        let window = windows.entry(client).or_insert_with(fresh);
        if window.end <= now {
            *window = fresh();
        }
        if window.count >= self.limit {
            return Some((window.end - now).as_secs_f64().ceil() as u64);
        }
        window.count += 1;
        None
    }
}

pub async fn rate_limit(
    limiter: Data<RateLimiter>,
    req: ServiceRequest,
    next: Next<BoxBody>,
) -> Result<ServiceResponse, Error> {
    if (matches!(req.path(), "/healthz" | "/mcp") || req.path().starts_with("/mcp/"))
        && let Some(seconds) = limiter.retry_after(client_address(&req), Instant::now())
    {
        return Ok(req.into_response(
            HttpResponse::TooManyRequests()
                .insert_header(("Retry-After", seconds.to_string()))
                .insert_header(("Cache-Control", "no-store"))
                .json(json!({"error":"rate_limited"})),
        ));
    }
    next.call(req).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bounded_windows_expire_and_do_not_slide() {
        let limiter = RateLimiter::new(1);
        let now = Instant::now();
        for i in 0..MAX_CLIENTS {
            assert_eq!(
                limiter.retry_after(Some(IpAddr::from((i as u32).to_be_bytes())), now),
                None
            );
        }
        assert_eq!(limiter.retry_after(None, now), None);
        assert_eq!(limiter.windows.lock().unwrap().len(), MAX_CLIENTS);
        assert_eq!(
            limiter.retry_after(None, now + Duration::from_millis(59_001)),
            Some(1)
        );
        assert_eq!(limiter.retry_after(None, now + WINDOW), None);
        assert_eq!(
            limiter.retry_after(Some(IpAddr::from([255; 4])), now + WINDOW),
            None
        );
        assert_eq!(limiter.windows.lock().unwrap().len(), 2);
    }
}
