//! DeepSeek adapter for the factory worker layer.
//!
//! Rust port of `workers/adapters/deepseek.py`.
//!
//! Uses the user-connected `custom.deepseek` credential via the authd
//! surrogate helper (never a raw key). Non-reasoning chat model only:
//! the reasoning models (`deepseek-v4-pro`, `deepseek-flash`) are
//! documented to leak chain-of-thought into stdout and are NOT used here.

use super::http::{extract_content, post_chat_completions, AdapterError};
use super::limits::limiter_for;
use super::Generator;

pub const HOST: &str = "api.deepseek.com";
pub const URL: &str = "https://api.deepseek.com/v1/chat/completions";
pub const CREDENTIAL: &str = "custom.deepseek";

pub fn model() -> String {
    std::env::var("FACTORY_DEEPSEEK_MODEL")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "deepseek-chat".to_string())
}

pub struct DeepSeek;

impl Generator for DeepSeek {
    /// Call DeepSeek chat completions. Hard timeout; raises on any failure.
    fn generate(
        &self,
        prompt: &str,
        max_tokens: i64,
        timeout_secs: u64,
    ) -> std::result::Result<String, AdapterError> {
        if prompt.trim().is_empty() {
            return Err(AdapterError::new("deepseek: empty prompt refused"));
        }
        limiter_for("deepseek").acquire()?;
        let response = post_chat_completions(
            URL,
            CREDENTIAL,
            HOST,
            &serde_json::json!({
                "model": model(),
                "messages": [{"role": "user", "content": prompt}],
                "max_tokens": max_tokens,
                "temperature": 0.2,
                "stream": false,
            }),
            timeout_secs,
        )?;
        extract_content(&response)
    }
}
