//! Organelle Factory Scheduler — deterministic work partitioning and dispatch.
//!
//! WORK ORDER: DETERMINISTIC ORGANELLE FACTORY (Zack, 2026-10-09)
//!
//! Pipeline: plain-text work order (numbered goals) → [`parser`] splits it into
//! typed, bounded [`partition::WorkUnit`]s → [`state`] tracks them in a FIFO
//! queue persisted to `state.json` → [`dispatch`] shells out to headless LLM
//! workers (one isolated worktree per unit, hard timeouts) → [`assemble`]
//! collects the independently-tested unit sources and wires them into a single
//! `build() -> organelle_core::Composed` organelle.
//!
//! 95% deterministic infrastructure, 5% generative work. No judge LLM.
//! Same input → same units, same queue order, same wiring. Always.

pub mod assemble;
pub mod dispatch;
pub mod organelle;
pub mod parser;
pub mod partition;
/// M1: canonical receipt hashing (LCJ-1 over the receipt payload).
pub mod receipt_hash;
pub mod state;
/// Typed-organelle support (OQ-1 fix): work-order dep injection,
/// the typedness assertion, codon extraction, manifest discovery.
pub mod typed;
/// Headless factory worker: Rust port of `workers/worker.py` + `workers/worktree.py`
/// + `workers/adapters/` (TASK 4 Phase E). The Python files stay as reference/archive;
/// this module is the live worker. Binary: `src/bin/factory-worker.rs`.
pub mod worker;

use thiserror::Error;

/// Every failure mode in the scheduler, typed. No panics in library code.
#[derive(Debug, Error)]
pub enum FactoryError {
    #[error("work-order parse error: {0}")]
    Parse(String),
    #[error("partition error: {0}")]
    Partition(String),
    #[error("state error: {0}")]
    State(String),
    #[error("dispatch error: {0}")]
    Dispatch(String),
    #[error("assembly error: {0}")]
    Assembly(String),
    /// A unit claiming typed has no typed references (OQ-1 fix): the
    /// green-stub hole — the factory used to report full green on a
    /// plain `Organelle` stub ordered as typed.
    #[error("typedness check failed: {0}")]
    Typedness(String),
    #[error("io error at {path}: {source}")]
    Io {
        path: String,
        #[source]
        source: std::io::Error,
    },
    #[error("worker layer unavailable: {0}")]
    WorkerUnavailable(String),
    #[error("timeout after {0}s: {1}")]
    Timeout(u64, String),
    #[error("path escapes workdir: {0}")]
    PathEscape(String),
    #[error("json error at {path}: {source}")]
    Json {
        path: String,
        #[source]
        source: serde_json::Error,
    },
}

/// Convenience alias.
pub type Result<T> = std::result::Result<T, FactoryError>;

/// Wrap an io error with the path it happened at.
pub(crate) fn io_err(path: impl Into<String>, source: std::io::Error) -> FactoryError {
    FactoryError::Io {
        path: path.into(),
        source,
    }
}
