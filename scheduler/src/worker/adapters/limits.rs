//! Per-provider rate limiting for factory LLM adapters.
//!
//! Rust port of `workers/adapters/_limits.py`.
//!
//! Simple sliding-window: at most `rpm` calls per rolling 60 seconds, per
//! provider, per process. When exhausted the call is REJECTED (raises
//! `RateLimited`) rather than queued — a factory worker must never block
//! indefinitely waiting on quota; the dispatcher re-routes instead.
//!
//! RPM comes from `workers/adapters/quotas.json` (resolved exe-relative
//! to the factory root, like the Python's `__file__`-relative path).
//! Any load failure falls back to 60, exactly as the Python does.

use super::http::AdapterError;
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Instant;

fn quotas_candidates() -> Vec<std::path::PathBuf> {
    let mut out = Vec::new();
    if let Ok(p) = std::env::var("FACTORY_QUOTAS_PATH") {
        if !p.is_empty() {
            out.push(std::path::PathBuf::from(p));
        }
    }
    // Factory-root-relative (walk up from the executable: bins live at
    // scheduler/target/<profile>/, test binaries one level deeper).
    if let Some(root) = crate::worker::worktree::find_factory_root() {
        out.push(root.join("workers/adapters/quotas.json"));
    }
    out
}

/// Load the RPM cap for a provider from quotas.json. Default 60 on any
/// failure (missing file, bad JSON, missing key, non-numeric value).
pub fn load_rpm(provider: &str) -> u32 {
    for path in quotas_candidates() {
        let Ok(text) = std::fs::read_to_string(&path) else {
            continue;
        };
        let Ok(data) = serde_json::from_str::<serde_json::Value>(&text) else {
            continue;
        };
        if let Some(rpm) = data.get(provider).and_then(|p| p.get("rpm")) {
            match rpm {
                serde_json::Value::Number(n) => {
                    if let Some(v) = n.as_u64() {
                        return v.min(u32::MAX as u64) as u32;
                    }
                }
                // Python int("30") parses numeric strings too.
                serde_json::Value::String(s) => {
                    if let Ok(v) = s.trim().parse::<u32>() {
                        return v;
                    }
                }
                _ => {}
            }
        }
        // File parsed but the provider has no usable rpm: Python's
        // `.get(provider, {}).get("rpm", 60)` also yields 60 here.
        return 60;
    }
    60
}

pub struct RateLimiter {
    pub provider: String,
    pub rpm: u32,
    calls: Mutex<VecDeque<Instant>>,
}

impl RateLimiter {
    pub fn new(provider: &str) -> Self {
        Self::with_rpm(provider, load_rpm(provider))
    }

    /// Test hook: build a limiter with an explicit cap.
    pub fn with_rpm(provider: &str, rpm: u32) -> Self {
        Self {
            provider: provider.to_string(),
            rpm,
            calls: Mutex::new(VecDeque::new()),
        }
    }

    /// Claim one call slot. Raises `RateLimited` if the window is full.
    pub fn acquire(&self) -> std::result::Result<(), AdapterError> {
        let now = Instant::now();
        let mut calls = self.calls.lock().unwrap_or_else(|e| e.into_inner());
        while let Some(front) = calls.front() {
            if *front <= now - std::time::Duration::from_secs(60) {
                calls.pop_front();
            } else {
                break;
            }
        }
        if calls.len() as u32 >= self.rpm {
            let oldest = *calls.front().unwrap();
            let retry_in = 60.0 - now.duration_since(oldest).as_secs_f64();
            return Err(AdapterError::rate_limited(format!(
                "provider {}: {} calls/min quota exhausted (retry in {:.1}s)",
                self.provider,
                self.rpm,
                retry_in.max(0.0)
            )));
        }
        calls.push_back(now);
        Ok(())
    }
}

static LIMITERS: OnceLock<Mutex<HashMap<String, Arc<RateLimiter>>>> = OnceLock::new();

/// The per-process limiter for a provider (created once, shared).
pub fn limiter_for(provider: &str) -> Arc<RateLimiter> {
    let map = LIMITERS.get_or_init(|| Mutex::new(HashMap::new()));
    let mut guard = map.lock().unwrap_or_else(|e| e.into_inner());
    guard
        .entry(provider.to_string())
        .or_insert_with(|| Arc::new(RateLimiter::new(provider)))
        .clone()
}
