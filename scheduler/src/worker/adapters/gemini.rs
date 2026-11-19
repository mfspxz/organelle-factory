//! Gemini adapter for the factory worker layer.
//!
//! Rust port of `workers/adapters/gemini.py`.
//!
//! Routes through Zack's ai-router worker (OpenAI-compatible). Credential
//! handling, preserved exactly:
//! 1. Primary: the keyman-controlled file key at
//!    `~/workspace/keys/ROUTER_KEY`, sent as a `Bearer` header — same
//!    lookup the router-call CLI uses. The key value is never logged.
//! 2. Last resort: the user-connected `custom.ai-router` vault surrogate
//!    via authd (never a raw key).

use super::http::{
    dynamic_credential_entry, extract_content, map_router_error, post_chat_completions,
    post_json_inner, AdapterError,
};
use super::limits::limiter_for;
use super::Generator;

pub const HOST: &str = "ai-router.cutecity.workers.dev";
pub const BASE: &str = "https://ai-router.cutecity.workers.dev";
pub const CREDENTIAL: &str = "custom.ai-router";

/// workers.dev sits behind Cloudflare bot checks: a bare HTTP-client UA
/// gets a 403 before auth is even evaluated (proven 2026-11-18).
const BROWSER_UA: &str = "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/126.0 Safari/537.36";

pub fn keyman_file() -> std::path::PathBuf {
    let home = std::env::var("HOME").unwrap_or_else(|_| "~".to_string());
    std::path::PathBuf::from(home).join("workspace/keys/ROUTER_KEY")
}

pub fn model() -> String {
    std::env::var("FACTORY_GEMINI_MODEL")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "gemini".to_string())
}

/// Keyman-controlled file key, same lookup the router-call CLI uses.
fn local_bearer() -> Option<String> {
    let key = std::fs::read_to_string(keyman_file()).ok()?;
    let key = key.trim().to_string();
    if key.is_empty() {
        None
    } else {
        Some(key)
    }
}

/// POST with the local file key. Error mapping matches the Python's
/// `_post_with_local_key`: timeout gets its own message, everything else
/// becomes `router call failed: {Type}: {msg[:300]}`.
fn post_with_local_key(
    url: &str,
    payload: &serde_json::Value,
    timeout_secs: u64,
) -> std::result::Result<serde_json::Value, AdapterError> {
    let bearer = local_bearer().unwrap_or_default();
    let headers = vec![
        ("Authorization".to_string(), format!("Bearer {bearer}")),
        ("User-Agent".to_string(), BROWSER_UA.to_string()),
    ];
    post_json_inner(url, &headers, payload, timeout_secs)
        .map_err(|e| map_router_error(e, url, timeout_secs))
}

pub struct Gemini;

impl Generator for Gemini {
    /// Call the router's chat completions, requesting the gemini lane.
    /// Hard timeout; raises on any failure.
    fn generate(
        &self,
        prompt: &str,
        max_tokens: i64,
        timeout_secs: u64,
    ) -> std::result::Result<String, AdapterError> {
        if prompt.trim().is_empty() {
            return Err(AdapterError::new("gemini: empty prompt refused"));
        }
        limiter_for("gemini").acquire()?;
        let payload = serde_json::json!({
            "model": model(),
            "messages": [{"role": "user", "content": prompt}],
            "max_tokens": max_tokens,
            "temperature": 0.2,
            "stream": false,
        });
        let url = format!("{BASE}/v1/chat/completions");
        let response = if local_bearer().is_some() {
            post_with_local_key(&url, &payload, timeout_secs)?
        } else {
            // Fall back to the vault surrogate (last resort; the file is
            // primary). Probe the surrogate first, like the Python's
            // add_surrogate_to_request on a dummy request.
            if let Err(e) = dynamic_credential_entry(CREDENTIAL, "access_token") {
                return Err(AdapterError::new(format!(
                    "no router key available (file {} missing, surrogate {CREDENTIAL} failed: {e})",
                    keyman_file().display()
                )));
            }
            post_chat_completions(&url, CREDENTIAL, HOST, &payload, timeout_secs)?
        };
        extract_content(&response)
    }
}
