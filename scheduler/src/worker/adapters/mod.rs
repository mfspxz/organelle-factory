//! Factory LLM provider adapters.
//!
//! Rust port of `workers/adapters/` (TASK 4 Phase E).

pub mod deepseek;
pub mod gemini;
pub mod http;
pub mod limits;
pub mod nvidia;

pub use http::{AdapterError, ErrorKind};

/// A provider that can generate code from a prompt. The real adapters
/// implement this; tests substitute a mock.
pub trait Generator: Send + Sync {
    fn generate(
        &self,
        prompt: &str,
        max_tokens: i64,
        timeout_secs: u64,
    ) -> Result<String, AdapterError>;
}

/// Known provider names, sorted (as in the Python's error message).
pub const KNOWN_PROVIDERS: [&str; 3] = ["deepseek", "gemini", "nvidia"];

/// Return the adapter for a provider name.
/// Err message mirrors the Python `KeyError` text:
/// `unknown provider '{name}'; known: ['deepseek', 'gemini', 'nvidia']`.
pub fn get(name: &str) -> Result<Box<dyn Generator>, String> {
    match name {
        "deepseek" => Ok(Box::new(deepseek::DeepSeek)),
        "gemini" => Ok(Box::new(gemini::Gemini)),
        "nvidia" => Ok(Box::new(nvidia::Nvidia)),
        _ => Err(format!(
            "unknown provider '{name}'; known: ['deepseek', 'gemini', 'nvidia']"
        )),
    }
}
