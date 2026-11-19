//! NVIDIA NIM adapter for the factory worker layer.
//!
//! Rust port of `workers/adapters/nvidia.py`.
//!
//! Uses the user-connected `custom.nvidia-nim` credential via the authd
//! surrogate helper (never a raw key). OpenAI-compatible endpoint at
//! integrate.api.nvidia.com. Non-reasoning instruct models only;
//! reasoning models answer in `reasoning_content`, which this adapter
//! refuses to use.

use super::http::{extract_content, post_chat_completions, AdapterError};
use super::limits::limiter_for;
use super::Generator;

pub const HOST: &str = "integrate.api.nvidia.com";
pub const URL: &str = "https://integrate.api.nvidia.com/v1/chat/completions";
pub const CREDENTIAL: &str = "custom.nvidia-nim";

pub fn model() -> String {
    std::env::var("FACTORY_NVIDIA_MODEL")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "meta/muse-glimmer-30b".to_string())
}

pub struct Nvidia;

impl Generator for Nvidia {
    /// Call NVIDIA NIM chat completions. Hard timeout; raises on any failure.
    fn generate(
        &self,
        prompt: &str,
        max_tokens: i64,
        timeout_secs: u64,
    ) -> std::result::Result<String, AdapterError> {
        if prompt.trim().is_empty() {
            return Err(AdapterError::new("nvidia: empty prompt refused"));
        }
        limiter_for("nvidia").acquire()?;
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
