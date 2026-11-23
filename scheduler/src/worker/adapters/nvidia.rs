//! NVIDIA NIM adapter for the factory worker layer.
//!
//! Rust port of `workers/adapters/nvidia.py`.
//!
//! Uses the user-connected `custom.nvidia-nim` credential via the authd
//! surrogate helper (never a raw key). OpenAI-compatible endpoint at
//! integrate.api.nvidia.com. Non-reasoning instruct models only;
//! reasoning models answer in `reasoning_content`, which this adapter
//! refuses to use.
//!
//! ADAPTIVE MODEL SELECTION (2026-11-19): NVIDIA is a SUITE, not one
//! model. The adapter picks per unit by size — dense units (large prompt
//! or large max_tokens) go to the biggest model, small/repair units flip
//! to a small fast model. Same thresholds as the ai-router's NVIDIA lane.
//! Factory pool = clean-content models only (bolt, laguna, gemma, 550b
//! all returned real `content` in live probes; lightning/glimmer/nano-omni
//! are reasoning models and stay out of the factory pool).
//! Env: FACTORY_NVIDIA_MODEL (dense tier, default 550b),
//! FACTORY_NVIDIA_FAST_MODEL (fast tier, default bolt-e4b),
//! FACTORY_NVIDIA_MEDIUM_MODEL (medium tier, default laguna-xs-2.1).
//! FACTORY_NVIDIA_MODEL_MODE=pin restores the old single-model behavior
//! (every unit gets FACTORY_NVIDIA_MODEL) — the escape hatch, not the default.

use super::http::{extract_content, post_chat_completions, AdapterError};
use super::limits::limiter_for;
use super::Generator;

pub const HOST: &str = "integrate.api.nvidia.com";
pub const URL: &str = "https://integrate.api.nvidia.com/v1/chat/completions";
pub const CREDENTIAL: &str = "custom.nvidia-nim";

pub const DENSE_DEFAULT: &str = "nvidia/nemotron-3-ultra-550b-a55b";
pub const FAST_DEFAULT: &str = "nvidia/nemotron-3.5-bolt-e4b";
pub const MEDIUM_DEFAULT: &str = "poolside/laguna-xs-2.1";

/// Selection thresholds — mirror the ai-router's NVIDIA lane exactly.
pub const DENSE_PROMPT_TOKENS: i64 = 4000;
pub const DENSE_MAX_TOKENS: i64 = 4096;
pub const SMALL_PROMPT_TOKENS: i64 = 1000;
pub const SMALL_MAX_TOKENS: i64 = 512;

fn env_or(var: &str, default: &str) -> String {
    std::env::var(var)
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| default.to_string())
}

/// Dense-tier model (also the legacy `model()` accessor).
pub fn model() -> String {
    env_or("FACTORY_NVIDIA_MODEL", DENSE_DEFAULT)
}

fn fast_model() -> String {
    env_or("FACTORY_NVIDIA_FAST_MODEL", FAST_DEFAULT)
}

fn medium_model() -> String {
    env_or("FACTORY_NVIDIA_MEDIUM_MODEL", MEDIUM_DEFAULT)
}

/// Estimated prompt tokens (~4 chars/token, same heuristic as ai-router).
pub fn estimate_prompt_tokens(prompt: &str) -> i64 {
    prompt.chars().count() as i64 / 4
}

/// Pure tier selection by size. Dense = big prompt or big output budget;
/// fast = small prompt AND small output budget; everything else = medium.
pub fn select_tier(prompt_tokens: i64, max_tokens: i64) -> &'static str {
    if prompt_tokens >= DENSE_PROMPT_TOKENS || max_tokens >= DENSE_MAX_TOKENS {
        "dense"
    } else if prompt_tokens < SMALL_PROMPT_TOKENS && max_tokens <= SMALL_MAX_TOKENS {
        "fast"
    } else {
        "medium"
    }
}

/// Per-unit model: adaptive by size, unless MODE=pin (legacy single model).
pub fn model_for(prompt: &str, max_tokens: i64) -> String {
    if std::env::var("FACTORY_NVIDIA_MODEL_MODE")
        .ok()
        .as_deref()
        == Some("pin")
    {
        return model();
    }
    match select_tier(estimate_prompt_tokens(prompt), max_tokens) {
        "fast" => fast_model(),
        "medium" => medium_model(),
        _ => model(),
    }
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
                "model": model_for(prompt, max_tokens),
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tier_dense_by_prompt_size() {
        assert_eq!(select_tier(4000, 128), "dense");
        assert_eq!(select_tier(9000, 128), "dense");
        assert_eq!(select_tier(3999, 128), "medium");
    }

    #[test]
    fn tier_dense_by_output_budget() {
        assert_eq!(select_tier(10, 4096), "dense");
        assert_eq!(select_tier(10, 32768), "dense");
        assert_eq!(select_tier(10, 4095), "medium");
    }

    #[test]
    fn tier_fast_needs_small_prompt_and_small_budget() {
        assert_eq!(select_tier(10, 128), "fast");
        assert_eq!(select_tier(999, 512), "fast");
        assert_eq!(select_tier(1000, 128), "medium");
        assert_eq!(select_tier(10, 513), "medium");
    }

    #[test]
    fn tier_medium_is_the_middle() {
        assert_eq!(select_tier(2000, 2048), "medium");
        assert_eq!(select_tier(500, 1024), "medium");
    }

    #[test]
    fn estimate_is_chars_over_four() {
        assert_eq!(estimate_prompt_tokens(""), 0);
        assert_eq!(estimate_prompt_tokens("abcd"), 1);
        assert_eq!(estimate_prompt_tokens(&"x".repeat(16000)), 4000);
    }

    #[test]
    fn defaults_are_the_clean_content_pool() {
        // Defaults must never name a reasoning model: the adapter refuses
        // reasoning_content, so a reasoning default would return empty code.
        assert_eq!(DENSE_DEFAULT, "nvidia/nemotron-3-ultra-550b-a55b");
        assert_eq!(FAST_DEFAULT, "nvidia/nemotron-3.5-bolt-e4b");
        assert_eq!(MEDIUM_DEFAULT, "poolside/laguna-xs-2.1");
    }
}
