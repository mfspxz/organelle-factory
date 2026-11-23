//! Factory worker: execute one bounded work unit in an isolated worktree.
//!
//! Rust port of `workers/worker.py` (TASK 4 Phase E). The Python files stay
//! as reference/archive; this module is the live worker.
//!
//! Usage:
//!     factory-worker --assignment assignment.json --out receipt.json
//!
//! CLI contract, exit codes, and receipt JSON shape are byte-compatible
//! with the Python worker:
//! - exit 0 = valence Positive, 1 = valence Negative, 2 = worker error
//!   (unusable assignment; no receipt written).
//! - receipt JSON: pretty-printed (2-space indent), keys sorted, trailing
//!   newline — the same bytes `json.dump(..., indent=2, sort_keys=True)`
//!   produces, except non-ASCII text is emitted as raw UTF-8 where Python
//!   escapes it (`ensure_ascii=True`); the parsed JSON is identical.
//!
//! `build_prompt`, `build_repair_prompt`, and `contract_definitions` are
//! byte-identical to the Python (golden-tested against fixtures captured
//! from the Python in `tests/fixtures/`).
//!
//! Documented divergences from the Python (all deliberate, all safe):
//! - `build_prompt` failing (contracts file unreadable) yields a Negative
//!   receipt instead of an uncaught traceback with no receipt.
//! - `timeout_secs: true` (JSON bool) is rejected; Python's
//!   `isinstance(True, int)` accepts it.
//! - `elapsed_secs` rounds half-away-from-zero; Python's `round` is
//!   half-even. Only the last digit of a timing can differ.
//! - Test output is decoded lossy UTF-8; Python's `text=True` raises on
//!   undecodable bytes.
//! - `max_tokens` must be an integer (or numeric string) when present;
//!   Python would crash with a traceback on other types.
//! - Worktree `destroy` uses plain `git worktree remove`, never `--force`
//!   (standing no-destructive-git-ops order; the Python used `--force`).
//! - The derive HARD RULE in `build_prompt` carries a carve-out for
//!   fields that cannot support a derive (Atomic*/trait objects/`&mut`/etc.),
//!   and `ensure_derives` downgrades the derive on such structs (2026-11-18,
//!   fb-durable FB1-U1 failed 3x on `Atomic<u64>: Clone`). The Python worker
//!   still mandates the full derive "No exceptions"; the Rust scheduler is
//!   the live path (zero Python invoked since 24386eb), so the live behavior
//!   is fixed and the Python text is stale until someone ports the carve-out.
//!   `rusqlite::Connection` joined the carve-out 2026-11-20 (lost-tech wave 4
//!   J5-u1 failed 3x across two providers: the guard upgraded the store's
//!   derive to the full set because `Connection` was not a marker — the
//!   same FB6-U1 failure mode, one more type).
//!   A partial existing derive is MERGED in place (never a second derive
//!   line — that is E0119, fb-durable FB2-U4 + FB4-U2), and a derive
//!   carrying a non-standard macro (thiserror::Error) is left untouched.
//! - Receipt `artifacts` lists ONLY the files the worker wrote for the
//!   unit (`src/<id>.rs`, `Cargo.toml`, `src/lib.rs`), not the whole git
//!   worktree (H2, 2026-11-19: the full walk listed 101 checkout files
//!   for a 1-file unit). The Python worker still collects everything.
//! - Receipts carry `test_tail_first` (the first test run's tail) next to
//!   `test_tail` (the last run's tail), so repair efficacy is measurable
//!   (H5, 2026-11-19). The Python worker keeps only the last tail.
//! - `repair_outcome` on a repair error records the error message, not
//!   just the exception type (H1, 2026-11-19): `repair_error: {Type}:
//!   {msg}` (truncated to 500 chars), matching the generate-failure
//!   format. The Python records the type only.

pub mod adapters;
pub mod worktree;

use adapters::http::AdapterError;
use adapters::Generator;
use crate::typed::{check_typedness, render_deps, DepSpec};
use serde_json::{Map, Value};
use std::collections::HashMap;
use std::io::Read;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};
use worktree::{Artifact, WorktreeError, WorktreeRoot};

/// An error inside the worker, carrying the Python exception type name
/// for receipt messages (`generate failed: {Type}: {msg}` and
/// `repair_error: {Type}: {msg}`).
#[derive(Debug, Clone)]
pub struct WorkerError {
    pub message: String,
    pub py_type: &'static str,
}

impl WorkerError {
    pub fn scope(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            py_type: "ValueError",
        }
    }

    pub fn io(source: std::io::Error) -> Self {
        Self {
            message: source.to_string(),
            py_type: "OSError",
        }
    }

    pub fn io_msg(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            py_type: "OSError",
        }
    }

    pub fn worktree(e: WorktreeError) -> Self {
        Self {
            message: e.0,
            py_type: "WorktreeError",
        }
    }

    pub fn adapter(e: AdapterError) -> Self {
        Self {
            py_type: e.py_type(),
            message: e.message,
        }
    }

    pub fn other(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            py_type: "RuntimeError",
        }
    }
}

impl std::fmt::Display for WorkerError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for WorkerError {}

impl From<WorktreeError> for WorkerError {
    fn from(e: WorktreeError) -> Self {
        Self::worktree(e)
    }
}

impl From<std::io::Error> for WorkerError {
    fn from(e: std::io::Error) -> Self {
        Self::io(e)
    }
}

pub type Result<T> = std::result::Result<T, WorkerError>;

// ---------------------------------------------------------------------------
// Assignment
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct TypeRefs {
    pub inputs: Vec<String>,
    pub outputs: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct Assignment {
    pub unit_id: String,
    pub goal: String,
    pub struct_name: String,
    pub trait_skeleton: String,
    pub type_refs: TypeRefs,
    pub worktree: String,
    pub provider: String,
    pub timeout_secs: i64,
    pub test_cmd: String,
    pub max_tokens: i64,
    pub input_hash: Option<String>,
    /// True when this unit is a TYPED organelle (OQ-1 fix): the prompt
    /// is the typed prompt, the test crate gets the declared deps, and
    /// the typedness check gates the valence flip.
    pub typed: bool,
    /// Extra dependencies for the unit's test crate (OQ-1 fix:
    /// WO-driven dep injection).
    pub deps: Vec<DepSpec>,
}

fn py_type_name(v: &Value) -> &'static str {
    match v {
        Value::Null => "NoneType",
        Value::Bool(_) => "bool",
        Value::Number(n) => {
            if n.is_f64() {
                "float"
            } else {
                "int"
            }
        }
        Value::String(_) => "str",
        Value::Array(_) => "list",
        Value::Object(_) => "dict",
    }
}

fn valid_unit_id(s: &str) -> bool {
    let b = s.as_bytes();
    !b.is_empty()
        && b.len() <= 64
        && b[0].is_ascii_alphanumeric()
        && b[1..]
            .iter()
            .all(|c| c.is_ascii_alphanumeric() || *c == b'_' || *c == b'-')
}

fn valid_struct_name(s: &str) -> bool {
    let mut chars = s.chars();
    match chars.next() {
        Some(c) if c.is_ascii_alphabetic() => {}
        _ => return false,
    }
    chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// Load and validate an assignment JSON file. Error messages mirror the
/// Python's `load_assignment` `ValueError` text.
pub fn load_assignment(path: &Path) -> std::result::Result<Assignment, String> {
    let text = std::fs::read_to_string(path)
        .map_err(|e| format!("cannot load assignment {}: {e}", path.display()))?;
    let data: Value = serde_json::from_str(&text)
        .map_err(|e| format!("cannot load assignment {}: {e}", path.display()))?;
    let obj = match data.as_object() {
        Some(o) => o,
        None => return Err("assignment must be a JSON object".to_string()),
    };
    let get_str = |field: &str| -> std::result::Result<String, String> {
        match obj.get(field) {
            None => Err(format!("assignment missing required field: {field}")),
            Some(Value::String(s)) => Ok(s.clone()),
            Some(other) => Err(format!(
                "assignment field '{field}' must be str, got {}",
                py_type_name(other)
            )),
        }
    };
    let unit_id = get_str("unit_id")?;
    let goal = get_str("goal")?;
    let struct_name = get_str("struct_name")?;
    let trait_skeleton = get_str("trait_skeleton")?;
    let worktree = get_str("worktree")?;
    let provider = get_str("provider")?;
    let test_cmd = get_str("test_cmd")?;
    let type_refs_v = match obj.get("type_refs") {
        None => return Err("assignment missing required field: type_refs".to_string()),
        Some(Value::Object(o)) => o,
        Some(other) => {
            return Err(format!(
                "assignment field 'type_refs' must be dict, got {}",
                py_type_name(other)
            ))
        }
    };
    let timeout_secs = match obj.get("timeout_secs") {
        None => return Err("assignment missing required field: timeout_secs".to_string()),
        Some(Value::Number(n)) => match n.as_i64() {
            Some(v) => v,
            None => {
                return Err(format!(
                    "assignment field 'timeout_secs' must be int, got {}",
                    py_type_name(obj.get("timeout_secs").unwrap())
                ))
            }
        },
        Some(other) => {
            return Err(format!(
                "assignment field 'timeout_secs' must be int, got {}",
                py_type_name(other)
            ))
        }
    };
    if !valid_unit_id(&unit_id) {
        return Err(format!("invalid unit_id '{unit_id}'"));
    }
    if !valid_struct_name(&struct_name) {
        return Err(format!("invalid struct_name '{struct_name}'"));
    }
    let mut type_refs = TypeRefs {
        inputs: Vec::new(),
        outputs: Vec::new(),
    };
    for key in ["inputs", "outputs"] {
        let list = match type_refs_v.get(key) {
            Some(Value::Array(a)) => a,
            _ => {
                return Err(format!(
                    "assignment type_refs must contain list '{key}'"
                ))
            }
        };
        let mut out = Vec::with_capacity(list.len());
        for item in list {
            match item.as_str() {
                Some(s) => out.push(s.to_string()),
                None => {
                    return Err(format!(
                        "assignment type_refs must contain list '{key}'"
                    ))
                }
            }
        }
        if key == "inputs" {
            type_refs.inputs = out;
        } else {
            type_refs.outputs = out;
        }
    }
    if timeout_secs < 1 {
        return Err("timeout_secs must be >= 1".to_string());
    }
    // Optional max_tokens: int(assignment.get("max_tokens", 32768)).
    let max_tokens = match obj.get("max_tokens") {
        None => 32768,
        Some(Value::Number(n)) => n.as_i64().unwrap_or(32768),
        Some(Value::String(s)) => s
            .trim()
            .parse::<i64>()
            .map_err(|_| "assignment field 'max_tokens' must be int".to_string())?,
        Some(_) => {
            return Err("assignment field 'max_tokens' must be int".to_string());
        }
    };
    let input_hash = obj
        .get("input_hash")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string());
    // Optional typed fields (OQ-1 fix): absent in assignments written
    // before the fix — default to a plain Composed unit with no extra
    // deps. Present-but-malformed is an error, not a silent default.
    let typed = match obj.get("typed") {
        None => false,
        Some(Value::Bool(b)) => *b,
        Some(other) => {
            return Err(format!(
                "assignment field 'typed' must be bool, got {}",
                py_type_name(other)
            ))
        }
    };
    let deps = match obj.get("deps") {
        None => Vec::new(),
        Some(Value::Array(_)) => serde_json::from_value::<Vec<DepSpec>>(
            obj.get("deps").unwrap().clone(),
        )
        .map_err(|e| format!("assignment field 'deps' is malformed: {e}"))?,
        Some(other) => {
            return Err(format!(
                "assignment field 'deps' must be list, got {}",
                py_type_name(other)
            ))
        }
    };
    Ok(Assignment {
        unit_id,
        goal,
        struct_name,
        trait_skeleton,
        type_refs,
        worktree,
        provider,
        timeout_secs,
        test_cmd,
        max_tokens,
        input_hash,
        typed,
        deps,
    })
}

// ---------------------------------------------------------------------------
// Prompt construction (byte-identical to the Python — golden-tested)
// ---------------------------------------------------------------------------

pub const CONTRACT_TYPE_NAMES: [&str; 8] = [
    "SourceDoc",
    "ParsedDoc",
    "Chunk",
    "Extraction",
    "Entity",
    "Triple",
    "Embedding",
    "Batch",
];

pub const CONTRACTS_SRC: &str =
    "/home/hatch/workspace/ingest-etl/organelle-contracts/src/lib.rs";

/// Authoritative contract struct definitions for units whose TypeRefs
/// name a contract type. Workers MUST NOT guess field names/types.
/// Only included when a contract type is actually referenced, so
/// non-wiring jobs pay nothing.
pub fn contract_definitions(type_refs: &TypeRefs) -> Result<String> {
    let mut names = std::collections::HashSet::new();
    for t in type_refs.inputs.iter().chain(type_refs.outputs.iter()) {
        let name = t.rsplit(':').next().unwrap_or(t.as_str());
        names.insert(name.to_string());
    }
    if !CONTRACT_TYPE_NAMES.iter().any(|n| names.contains(*n)) {
        return Ok(String::new());
    }
    let src = std::fs::read_to_string(CONTRACTS_SRC).map_err(WorkerError::io)?;
    Ok(format!(
        "\nCONTRACT TYPE DEFINITIONS (authoritative — use these EXACT field \
         names and types; do not guess, invent, or re-declare them):\n\
         ```rust\n{src}```\n"
    ))
}

/// Bounded prompt: goal + skeleton + hard constraints. Nothing else.
/// Plain units get the Composed prompt (byte-identical to the Python's
/// `build_prompt`); typed units get the typed prompt (OQ-1 fix).
pub fn build_prompt(assignment: &Assignment) -> Result<String> {
    if assignment.typed {
        build_typed_prompt(assignment)
    } else {
        build_composed_prompt(assignment)
    }
}

/// The Composed prompt. Byte-identical to the Python's `build_prompt`.
pub fn build_composed_prompt(assignment: &Assignment) -> Result<String> {
    let inputs = if assignment.type_refs.inputs.is_empty() {
        "(none)".to_string()
    } else {
        assignment.type_refs.inputs.join(", ")
    };
    let outputs = if assignment.type_refs.outputs.is_empty() {
        "(none)".to_string()
    } else {
        assignment.type_refs.outputs.join(", ")
    };
    let contracts = contract_definitions(&assignment.type_refs)?;
    let mut s = String::new();
    s.push_str("You are implementing ONE organelle in the organelle-core framework.\n");
    s.push_str("Implement the Organelle trait EXACTLY as specified below. Output ONLY ");
    s.push_str("the complete Rust source code for the file, no prose, no markdown fences.\n");
    s.push_str(&format!("\nGOAL: {}\n", assignment.goal));
    s.push_str(&format!(
        "\nThe struct MUST be named exactly: {}\n",
        assignment.struct_name
    ));
    s.push_str(&format!(
        "\nDeclared input TypeRefs (membrane must accept exactly these, in order): {inputs}\n"
    ));
    s.push_str(&format!(
        "Declared output TypeRefs (must produce exactly these, in order): {outputs}\n"
    ));
    s.push_str("\nTrait skeleton (fill in; keep every signature identical):\n");
    s.push_str(&format!("{}\n", assignment.trait_skeleton));
    s.push_str(&contracts);
    s.push_str("\nHARD RULES:\n");
    s.push_str("- Implement `organelle_core::Organelle` for the struct with the exact TypeRefs above.\n");
    s.push_str("- No network access. No filesystem access except where the goal requires it.\n");
    s.push_str("- Dependencies available: organelle-core, organelle-contracts (shared pipeline types: SourceDoc, ParsedDoc, Chunk, Extraction, Entity, Triple, Embedding, Batch + State/Stage/EvidenceAnchor + stable_id), serde, serde_json, thiserror, sha2, hex, rusqlite (bundled SQLite, backup API enabled). Nothing else.\n");
    s.push_str("- When a declared input/output TypeRef names a contract type (e.g. %global:Chunk), deserialize the TypedValue data into that contract struct with serde_json::from_value and serialize outputs with serde_json::to_value — never re-declare the contract struct yourself, and never pass contract data as untyped JSON strings.\n");
    s.push_str("- Deterministic: no timestamps, no randomness, no environment reads in outputs.\n");
    s.push_str("- Include a #[cfg(test)] module with unit tests proving the behavior.\n");
    s.push_str("- The code must compile under `cargo test` with no warnings treated as errors.\n");
    s.push_str("- EVERY struct and enum you define MUST carry #[derive(Debug, Clone, Serialize, Deserialize)] UNLESS a field cannot support one of those derives (see next rule). No other exceptions.\n");
    s.push_str("- If a field cannot support a derive, DROP that derive for the whole struct — never derive what cannot compile. AtomicU64/Atomic* are not Clone or Serialize: omit Clone and Serialize/Deserialize (keep Debug; implement Clone manually via load+new ONLY if the code actually clones the struct). Trait objects (Box<dyn ...>) and &mut references (including lifetime-qualified &'a mut) are not Clone, Serialize, or Debug: omit all four derives, or implement Debug manually. Channels, JoinHandle, File, RefCell, rusqlite::Connection are not Clone or Serialize: omit Clone and Serialize/Deserialize (keep Debug). Error types (std::io::Error, serde_json::Error, rusqlite::Error, Box<dyn Error>, thiserror enums holding them) are not Clone or Serialize: error enums/structs derive Debug only (thiserror's own #[derive(Error)] is separate and fine). Where a single field blocks Serialize but the rest of the struct is serializable, mark that field #[serde(skip)] instead of dropping Serialize (the field type must implement Default for Deserialize; AtomicU64 does). If you use a non-standard derive macro (e.g. thiserror::Error), the factory's derive guard leaves your derive line untouched — you own it: derive ONLY traits the fields support; for an error enum holding io::Error/serde_json::Error/etc. that is Debug + thiserror::Error and nothing else (never add Clone/Serialize to it).\n");
    s.push_str("- Write exactly ONE #[derive(...)] line per struct or enum — never two derive lines on the same item (duplicate derives are a compile error).\n");
    s.push_str("- The organelle struct named in the assignment MUST be a unit struct (no fields) that implements Organelle directly. Data it needs lives in separate plain structs with different names. Never name a data struct after the organelle, and never create a second `<Name>Organelle` struct — the assembler constructs the named struct with `Box::new(<Name>)`, which only works for a unit struct.\n");
    s.push_str("\nREAL organelle_core API (use EXACTLY this; do not invent methods):\n");
    s.push_str("- `pub struct TypedValue { pub type_ref: TypeRef, pub data: serde_json::Value, pub hash: String }`\n");
    s.push_str("- `TypedValue::new(type_ref: TypeRef, data: serde_json::Value) -> TypedValue` (computes hash)\n");
    s.push_str("- Read payload via `input.data`, NOT via invented accessors.\n");
    s.push_str("- `pub struct TypeRef { pub layer: Layer, pub name: String }`; `TypeRef::new(layer, name)`.\n");
    s.push_str("- `pub enum Layer { Global, Domain }`; `pub enum MutationClass { ReadOnly, Pure, Write }`.\n");
    s.push_str("- `pub enum OrganelleError { MembraneRejected(String), ExecutionFailed(String), OutputInvalid(String), TypeMismatch { expected: String, got: String } }` — use EXACTLY these variants.\n");
    Ok(s)
}

/// The typed prompt (OQ-1 fix): the unit implements
/// `organelle_typed::TypedOrganelle`, following ref-typed-hash. The
/// skeleton carries the exact trait shape; the hard rules carry the
/// typed-specific constraints (no `organelle_core::Organelle` impl,
/// `new()` constructor, manifest emitted by a test).
pub fn build_typed_prompt(assignment: &Assignment) -> Result<String> {
    let inputs = if assignment.type_refs.inputs.is_empty() {
        "(none)".to_string()
    } else {
        assignment.type_refs.inputs.join(", ")
    };
    let outputs = if assignment.type_refs.outputs.is_empty() {
        "(none)".to_string()
    } else {
        assignment.type_refs.outputs.join(", ")
    };
    let contracts = contract_definitions(&assignment.type_refs)?;
    let mut extra = String::new();
    if !assignment.deps.is_empty() {
        let names: Vec<&str> = assignment.deps.iter().map(|d| d.name.as_str()).collect();
        extra = format!(" PLUS {}", names.join(", "));
    }
    let mut s = String::new();
    s.push_str("You are implementing ONE TYPED organelle in the organelle-typed framework.\n");
    s.push_str("Implement the TypedOrganelle trait EXACTLY as specified below. Output ONLY ");
    s.push_str("the complete Rust source code for the file, no prose, no markdown fences.\n");
    s.push_str(&format!("\nGOAL: {}\n", assignment.goal));
    s.push_str(&format!(
        "\nThe struct MUST be named exactly: {}\n",
        assignment.struct_name
    ));
    s.push_str(&format!(
        "\nDeclared input TypeRefs (membrane must accept exactly these, in order): {inputs}\n"
    ));
    s.push_str(&format!(
        "Declared output TypeRefs (must produce exactly these, in order): {outputs}\n"
    ));
    s.push_str("\nTrait skeleton (fill in; keep every signature identical):\n");
    s.push_str(&format!("{}\n", assignment.trait_skeleton));
    s.push_str(&contracts);
    s.push_str("\nHARD RULES:\n");
    s.push_str("- Implement `organelle_typed::TypedOrganelle` for the struct with the typed Input/Output types from the goal. Do NOT implement `organelle_core::Organelle` for the struct — the typed path registers it via `TypedDispatcher::register_typed`.\n");
    s.push_str("- The struct MUST provide `pub fn new() -> Self` (the assembler constructs it that way). It may hold its V1 manifest as a field, or build the manifest fresh in `manifest_v1()`.\n");
    s.push_str("- Declare `pub const CODON: &str` (short codon from the goal) and `pub const VERSION: &str`.\n");
    s.push_str(&format!("- Dependencies available: organelle-core, organelle-contracts (shared pipeline types: SourceDoc, ParsedDoc, Chunk, Extraction, Entity, Triple, Embedding, Batch + State/Stage/EvidenceAnchor + stable_id), serde, serde_json, thiserror, sha2, hex, rusqlite (bundled SQLite, backup API enabled){extra}. Nothing else.\n"));
    s.push_str("- GO ontology terms must be in the GO-50 lock; leave the domain and client arrays EMPTY (no DO-25/CO-25 locks exist — non-empty bindings are refused).\n");
    s.push_str("- Claim truth and payload provenance are SEPARATE fields on every TypedOutcome — never collapse them into one valence.\n");
    s.push_str("- No network access. No filesystem access except the manifest-emission test below.\n");
    s.push_str("- Deterministic: no timestamps, no randomness, no environment reads in outputs.\n");
    s.push_str("- Include a #[cfg(test)] module with unit tests proving the behavior, including: the manifest validates against `LockRegistry::with_go50()`; at least one op round-trips through `TypedDispatcher` with the exact expected output; and a test that serializes `manifest_v1()` to `manifests/<codon>.v1.json` (the assembler carries that file through and validates it).\n");
    s.push_str("- The code must compile under `cargo test` with no warnings treated as errors.\n");
    s.push_str("- EVERY struct and enum you define MUST carry #[derive(Debug, Clone, Serialize, Deserialize)] UNLESS a field cannot support one of those derives (see next rule). No other exceptions.\n");
    s.push_str("- If a field cannot support a derive, DROP that derive for the whole struct — never derive what cannot compile. AtomicU64/Atomic* are not Clone or Serialize: omit Clone and Serialize/Deserialize (keep Debug; implement Clone manually via load+new ONLY if the code actually clones the struct). Trait objects (Box<dyn ...>) and &mut references (including lifetime-qualified &'a mut) are not Clone, Serialize, or Debug: omit all four derives, or implement Debug manually. Channels, JoinHandle, File, RefCell, rusqlite::Connection are not Clone or Serialize: omit Clone and Serialize/Deserialize (keep Debug). Error types (std::io::Error, serde_json::Error, rusqlite::Error, Box<dyn Error>, thiserror enums holding them) are not Clone or Serialize: error enums/structs derive Debug only (thiserror's own #[derive(Error)] is separate and fine). Where a single field blocks Serialize but the rest of the struct is serializable, mark that field #[serde(skip)] instead of dropping Serialize (the field type must implement Default for Deserialize; AtomicU64 does). If you use a non-standard derive macro (e.g. thiserror::Error), the factory's derive guard leaves your derive line untouched — you own it: derive ONLY traits the fields support; for an error enum holding io::Error/serde_json::Error/etc. that is Debug + thiserror::Error and nothing else (never add Clone/Serialize to it).\n");
    s.push_str("- Write exactly ONE #[derive(...)] line per struct or enum — never two derive lines on the same item (duplicate derives are a compile error).\n");
    s.push_str("\nREAL organelle_typed API (use EXACTLY this; do not invent methods):\n");
    s.push_str("- `pub trait TypedOrganelle: Send + Sync { type Input: DeserializeOwned; type Output: Serialize; fn manifest_v1(&self) -> OrganelleManifestV1; fn handle_typed(&self, capsule: &EnvironmentCapsule, host: &dyn HostRef, op: &str, input: Self::Input) -> Result<TypedOutcome<Self::Output>, TypedError>; }`\n");
    s.push_str("- `pub struct TypedOutcome<O> { pub output: O, pub truth: ClaimTruth, pub provenance: PayloadProvenance }`\n");
    s.push_str("- `ClaimTruth::proven(basis)` / `::candidate(basis)` / `::disproven(basis)`; `PayloadProvenance::computed_locally(&input_value, \"codon@version\")`; `TypedError::validation(msg)` / `::not_found(msg)` / `::denied(msg)` / `::internal(msg)`.\n");
    s.push_str("- `TypedDispatcher::new(organelle_host::Host::new(), LockRegistry::with_go50())`, `dispatcher.register_typed(MyStruct::new())`, `organelle_typed::validate_manifest_v1(&manifest, &locks)`.\n");
    // The r3 probe failed on invented test-side API (13 compile errors,
    // all in tests): `dispatch_typed` does not exist, neither does
    // `EnvironmentCapsule::default()`, and `HostRef` is implemented for
    // `Host`, not for `Arc<Host>`. Pin the real shapes here so the next
    // typed unit cannot invent them.
    s.push_str("- Round-trip test through the dispatcher (EXACT — there is NO `dispatch_typed` method): `let ok = d.dispatch(organelle_typed::InvocationEnvelope::native(\"test\", CODON, \"ping\", serde_json::json!({\"message\": \"hi\"}))).unwrap(); assert_eq!(ok.output[\"echo\"], serde_json::json!(\"hi\"));` — `dispatch` takes an `InvocationEnvelope` (native(caller, codon, op, input: Value)) and returns `Result<TypedCallOk, TypedDispatchError>`; `ok.output` is the JSON `Value`.\n");
    s.push_str("- Direct `handle_typed` calls in tests (negative cases only): the capsule is `EnvironmentCapsule::from_context(&organelle_host::CallContext::new(\"test\", vec![]))` — there is NO `EnvironmentCapsule::default()`. The host is `let host = organelle_host::Host::new();` (an `Arc<Host>`); pass `host.as_ref()` as the `&dyn HostRef` — `HostRef` is implemented for `Host`, NOT for `Arc<Host>`, so `&host` does not compile.\n");
    Ok(s)
}

// ---------------------------------------------------------------------------
// Code guards (byte-identical to the Python — golden-tested)
// ---------------------------------------------------------------------------

/// Ensure `use serde::{Serialize, Deserialize};` is present.
///
/// The derive guard adds derives; without the import they don't resolve.
/// Insert after the last leading `use` line, else at the top.
pub fn ensure_serde_import(code: &str) -> String {
    if code.contains("use serde::") {
        return code.to_string();
    }
    // Python str.split("\n") keeps a trailing empty element; Rust
    // split('\n') does the same (lines() does not — don't use it here).
    let mut lines: Vec<&str> = code.split('\n').collect();
    let mut insert_at = 0usize;
    for (i, line) in lines.iter().enumerate() {
        let s = line.trim();
        if s.starts_with("use ") && !s.starts_with("use serde") {
            insert_at = i + 1;
        } else if !s.is_empty() && !s.starts_with("//") && !s.starts_with("use ") {
            break;
        }
    }
    lines.insert(insert_at, "use serde::{Deserialize, Serialize};");
    lines.join("\n")
}

/// A mutable reference in a struct/enum body: `&mut T` or a
/// lifetime-qualified `&'a mut T`. A plain `body.contains("&mut")` misses
/// the lifetime form (`&'a mut` has `'a` between `&` and `mut`), and a
/// `&'a mut Connection` field then keeps the full derive and fails with
/// E0277 (`&mut Connection: Deserialize` not satisfied) — fb-durable
/// FB3-U2 att6. Shared references (`&'a str`, `&'a T`) are Clone and do
/// NOT match: only `mut` after the optional lifetime counts.
fn has_mut_ref(body: &str) -> bool {
    let bytes = body.as_bytes();
    let mut k = 0;
    while k < bytes.len() {
        if bytes[k] == b'&' {
            let mut j = k + 1;
            // Optional lifetime: `'ident`.
            if j < bytes.len() && bytes[j] == b'\'' {
                j += 1;
                while j < bytes.len() && (bytes[j].is_ascii_alphanumeric() || bytes[j] == b'_') {
                    j += 1;
                }
            }
            while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                j += 1;
            }
            if body[j..].starts_with("mut")
                && (j + 3 >= bytes.len()
                    || !(bytes[j + 3].is_ascii_alphanumeric() || bytes[j + 3] == b'_'))
            {
                return true;
            }
        }
        k += 1;
    }
    false
}

/// Field-type tokens whose presence in a struct/enum body makes the full
/// `#[derive(Debug, Clone, Serialize, Deserialize)]` uncompilable:
/// `Atomic*` is neither Clone nor Serialize; trait objects (`dyn`) are
/// neither Clone, Serialize, nor Debug (no Debug bound); `&mut`,
/// including lifetime-qualified `&'a mut`, channels, `JoinHandle`, `File`,
/// `Child`, `RefCell`/`Cell`, `rusqlite::Connection` are not Clone or
/// Serialize; error types
/// (`std::io::Error`, `serde_json::Error`, `rusqlite::Error`,
/// `anyhow::Error`, any type literally named `Error`)
/// are not Clone or Serialize. `dyn` additionally breaks Debug, so a body
/// containing it gets NO derive at all; other markers downgrade to
/// `#[derive(Debug)]`. (`Connection` is matched as a bare token: the
/// import is `use rusqlite::{params, Connection};`, so the body holds just
/// `Connection`. A local type literally named `Connection` that IS
/// Clone+Serialize would also downgrade — the safe direction, per the
/// downgrade-more-never-less doctrine. 2026-11-20, lost-tech wave 4
/// J5-u1 failed 3x across two providers on exactly this gap.)
fn derive_markers(body: &str) -> (bool, bool) {
    let has_token = |tok: &str| {
        body.split(|c: char| !c.is_alphanumeric() && c != '_')
            .any(|w| w == tok)
    };
    let has_dyn = has_token("dyn");
    let has_atomic = body
        .split(|c: char| !c.is_alphanumeric() && c != '_')
        .any(|w| w.starts_with("Atomic"));
    let has_error = has_token("Error")
        || body.contains("io::Error")
        || body.contains("serde_json::Error")
        || body.contains("rusqlite::Error")
        || body.contains("anyhow::Error");
    let has_other = has_atomic
        || has_error
        || ["Receiver", "JoinHandle", "MutexGuard", "RwLockReadGuard", "RwLockWriteGuard", "RefCell", "Cell", "File", "Child", "Connection"]
        .iter()
        .any(|t| has_token(t))
        || body.contains("mpsc::")
        || has_mut_ref(body);
    (has_dyn, has_other)
}

/// Scan the body of the item starting at `lines[start]` (a `pub struct` /
/// `pub enum` line) and return its text: the item line plus following lines
/// until the braces balance, a `;` ends a unit/tuple item, or the cap.
/// Brace counting is naive (braces in strings/comments miscount) — good
/// enough for generated item definitions, which carry no such braces.
/// Comment-only lines are excluded: a doc comment mentioning `Error` must
/// not downgrade a struct that holds no error-typed field.
fn item_body(lines: &[&str], start: usize) -> String {
    let mut body = String::new();
    let mut depth: i32 = 0;
    let mut saw_brace = false;
    for line in lines.iter().skip(start).take(120) {
        if !line.trim_start().starts_with("//") {
            body.push_str(line);
            body.push('\n');
        }
        for c in line.chars() {
            match c {
                '{' => {
                    depth += 1;
                    saw_brace = true;
                }
                '}' => depth -= 1,
                _ => {}
            }
        }
        if saw_brace && depth <= 0 {
            break;
        }
        if !saw_brace && line.trim_end().ends_with(';') {
            break;
        }
    }
    body
}

/// The type name declared on a `pub struct X` / `pub enum X` line
/// (`pub struct Counter<'a>` -> `Counter`; `pub enum Color` -> `Color`).
/// Returns `None` when the line declares no named item.
fn item_name(line: &str) -> Option<String> {
    let stripped = line.trim();
    let rest = stripped
        .strip_prefix("pub struct ")
        .or_else(|| stripped.strip_prefix("pub enum "))?;
    let name: String = rest
        .chars()
        .take_while(|c| c.is_alphanumeric() || *c == '_')
        .collect();
    if name.is_empty() {
        None
    } else {
        Some(name)
    }
}

/// Transitive derive markers for every `pub struct`/`pub enum` in the
/// file: a type's markers are its own direct markers plus the markers of
/// every locally-defined type named in its body, closed to a fixpoint.
/// A struct holding a `CfProxyProvider` (which holds `AtomicU64`) cannot
/// derive Clone/Serialize either — the direct scan alone misses that,
/// and the guard used to upgrade such a holder to the full derive, which
/// cannot compile (2026-11-18, fb-durable FB6-U1 x4: the pair struct
/// failed identically across two providers because the guard rewrote the
/// providers' correct `#[derive(Debug)]`). Duplicate names merge with OR
/// (the safe direction: downgrade more, never less).
fn collect_item_markers(lines: &[&str]) -> HashMap<String, (bool, bool)> {
    let mut bodies: HashMap<String, String> = HashMap::new();
    let mut markers: HashMap<String, (bool, bool)> = HashMap::new();
    for (i, line) in lines.iter().enumerate() {
        let stripped = line.trim();
        if !(stripped.starts_with("pub struct ") || stripped.starts_with("pub enum ")) {
            continue;
        }
        let Some(name) = item_name(line) else {
            continue;
        };
        let body = item_body(lines, i);
        let (dyn_m, other_m) = derive_markers(&body);
        bodies
            .entry(name.clone())
            .and_modify(|b| {
                b.push('\n');
                b.push_str(&body);
            })
            .or_insert(body);
        markers
            .entry(name)
            .and_modify(|(d, o)| {
                *d |= dyn_m;
                *o |= other_m;
            })
            .or_insert((dyn_m, other_m));
    }
    // Fixpoint: propagate markers through local type references. Bounded
    // by the number of types; each round strictly grows the marked set
    // or terminates.
    for _ in 0..=bodies.len() {
        let mut changed = false;
        for (name, body) in &bodies {
            let mut acc = markers[name];
            for tok in body.split(|c: char| !c.is_alphanumeric() && c != '_') {
                if tok == name {
                    continue;
                }
                if let Some((d, o)) = markers.get(tok) {
                    let next = (acc.0 || *d, acc.1 || *o);
                    if next != acc {
                        acc = next;
                        changed = true;
                    }
                }
            }
            markers.insert(name.clone(), acc);
        }
        if !changed {
            break;
        }
    }
    markers
}

/// Derive macros the guard manages. Anything else in a derive list (e.g.
/// `thiserror::Error`) is provider-owned: the guard leaves that derive
/// line untouched rather than risk breaking the macro's own contract.
const STANDARD_DERIVES: [&str; 11] = [
    "Debug",
    "Clone",
    "Copy",
    "PartialEq",
    "Eq",
    "PartialOrd",
    "Ord",
    "Hash",
    "Default",
    "Serialize",
    "Deserialize",
];

/// The last path segment of a derive trait (`thiserror::Error` -> `Error`).
fn derive_base(trait_name: &str) -> &str {
    trait_name.rsplit("::").next().unwrap_or(trait_name)
}

/// Parse the trait list out of a `#[derive(...)]` line. Returns `None`
/// when the line is not a derive attribute.
fn parse_derive_traits(line: &str) -> Option<Vec<String>> {
    let start = line.find("derive(")? + "derive(".len();
    let rest = &line[start..];
    let end = rest.find(')')?;
    Some(
        rest[..end]
            .split(',')
            .map(|t| t.trim().to_string())
            .filter(|t| !t.is_empty())
            .collect(),
    )
}

/// Merge an existing standard-only derive with the target set: the target
/// traits, plus (when `keep_extra`) any non-managed standard traits the
/// provider already had (Copy, PartialEq, ...). Output is one line in
/// canonical order, deduplicated by last path segment. Returns `None`
/// when the merged set is empty (the derive line is dropped).
fn merge_derive(existing: &[String], target: &[&str], keep_extra: bool) -> Option<String> {
    let mut out: Vec<&str> = Vec::new();
    for t in STANDARD_DERIVES {
        if target.contains(&t)
            || (keep_extra && existing.iter().any(|e| derive_base(e) == t))
        {
            out.push(t);
        }
    }
    if out.is_empty() {
        None
    } else {
        Some(format!("#[derive({})]", out.join(", ")))
    }
}

/// Ensure every pub struct/enum carries the serde derives.
///
/// Providers intermittently miss derives despite prompt instructions.
/// Mechanical fix: scan for type definitions lacking the derive and
/// insert it. Idempotent.
///
/// Downgrade (2026-11-18, fb-durable FB1-U1 x3 + FB4-U1): the full derive
/// cannot compile on a struct holding `AtomicU64` (not Clone/Serialize)
/// or a trait object (not Debug/Clone/Serialize) — the old guard added it
/// anyway, so those units failed identically on every attempt. Now the
/// guard scans the item body first: a `dyn` body gets NO derive (the
/// provider implements Debug manually or omits it, per the prompt
/// carve-out); any other marker body is downgraded to `#[derive(Debug)]`
/// (an existing full derive is replaced in place); marker-free items keep
/// the old behavior exactly.
///
/// Merge (2026-11-18, fb-durable FB2-U4 + FB4-U2): a partial existing
/// derive (`#[derive(Debug, thiserror::Error)]`, `#[derive(Debug, Clone)]`)
/// used to get a SECOND full derive line appended — Debug derived twice
/// is E0119. Now a standard-only partial derive is MERGED in place into
/// one line (target traits + any extra standard traits the provider had);
/// a derive carrying a non-standard macro (thiserror::Error) is left
/// untouched — the provider owns it, and merging or downgrading it would
/// break the macro's own contract (thiserror's Error impl needs Debug).
///
/// Transitive (2026-11-18, fb-durable FB6-U1 x4): the marker scan used
/// to be shallow — a struct holding another local type that holds
/// `AtomicU64` (or a trait object) looked marker-free, so the guard
/// upgraded its correct `#[derive(Debug)]` to the full derive, which
/// cannot compile. The failure reproduced identically across two
/// providers because it was never the models' fault: the guard rewrote
/// their output after generation, and the repair loop re-applied the
/// same rewrite. Markers are now resolved transitively over local type
/// references (see `collect_item_markers`) before any merge/insert.
pub fn ensure_derives(code: &str) -> String {
    let derive = "#[derive(Debug, Clone, Serialize, Deserialize)]";
    let debug_only = "#[derive(Debug)]";
    let lines: Vec<&str> = code.split('\n').collect();
    let markers = collect_item_markers(&lines);
    let mut out: Vec<String> = Vec::new();
    for (i, line) in lines.iter().enumerate() {
        let stripped = line.trim();
        if stripped.starts_with("pub struct ") || stripped.starts_with("pub enum ") {
            // Walk back over blank lines, attribute lines, and doc/comment
            // lines to find an existing derive directly above this item.
            let mut j = out.len() as i64 - 1;
            let mut derive_idx: Option<usize> = None;
            while j >= 0 {
                let s = out[j as usize].trim();
                if s.is_empty() || s.starts_with("#[") || s.starts_with("///") || s.starts_with("//")
                {
                    if s.contains("derive") {
                        derive_idx = Some(j as usize);
                        break;
                    }
                    j -= 1;
                } else {
                    break;
                }
            }
            let body = item_body(&lines, i);
            // Transitive markers: a holder of a marker-bearing local
            // type inherits the markers (see collect_item_markers).
            // Fall back to the direct scan only when the item has no
            // name the pre-pass could key on.
            let (has_dyn, has_other) = item_name(line)
                .and_then(|n| markers.get(&n).copied())
                .unwrap_or_else(|| derive_markers(&body));
            let indent_len = line.len() - line.trim_start().len();
            let indent = &line[..indent_len];
            match derive_idx {
                Some(idx) => {
                    let traits = parse_derive_traits(&out[idx]).unwrap_or_default();
                    let provider_owned = traits
                        .iter()
                        .any(|t| !STANDARD_DERIVES.contains(&derive_base(t)));
                    if provider_owned {
                        // A derive carrying a non-standard macro (e.g.
                        // thiserror::Error) is the provider's own: leave
                        // it untouched. Merging would duplicate Debug
                        // (E0119) and downgrading would break the macro's
                        // contract (thiserror's Error impl needs Debug).
                    } else if has_dyn {
                        // No derive compiles on a trait-object field.
                        out.remove(idx);
                    } else if has_other {
                        match merge_derive(&traits, &["Debug"], false) {
                            Some(m) => out[idx] = format!("{indent}{m}"),
                            None => {
                                out.remove(idx);
                            }
                        }
                    } else {
                        match merge_derive(
                            &traits,
                            &["Debug", "Clone", "Serialize", "Deserialize"],
                            true,
                        ) {
                            Some(m) => out[idx] = format!("{indent}{m}"),
                            None => {
                                out.remove(idx);
                            }
                        }
                    }
                }
                None => {
                    if has_dyn {
                        // No derive compiles on a trait-object field.
                    } else if has_other {
                        out.push(format!("{indent}{debug_only}"));
                    } else {
                        out.push(format!("{indent}{derive}"));
                    }
                }
            }
        }
        out.push(line.to_string());
    }
    out.join("\n")
}

// ---------------------------------------------------------------------------
// Worktree writes
// ---------------------------------------------------------------------------

/// Write generated code into the worktree. Rejects any path escape.
pub fn scoped_write(
    roots: &WorktreeRoot,
    worktree_root: &str,
    unit_id: &str,
    code: &str,
) -> Result<PathBuf> {
    let root = worktree::scoped(roots, Path::new(worktree_root))?;
    if !root.is_dir() {
        return Err(WorkerError::scope(format!(
            "worktree does not exist: '{worktree_root}'"
        )));
    }
    // Providers sometimes wrap code in markdown fences despite the prompt
    // saying not to. Strip them defensively — a fence is never valid Rust.
    let mut code = code.to_string();
    let stripped = code.trim().to_string();
    if stripped.starts_with("```") {
        let mut lines: Vec<&str> = stripped.split('\n').collect();
        lines.remove(0); // drop opening fence
        if let Some(last) = lines.last() {
            if last.trim().starts_with("```") {
                lines.pop(); // drop closing fence
            }
        }
        code = lines.join("\n");
    }
    let src_dir = root.join("src");
    std::fs::create_dir_all(&src_dir).map_err(WorkerError::io)?;
    let target = worktree::realpath_lexical(&src_dir.join(format!("{unit_id}.rs")));
    let want = root.join("src").join(format!("{unit_id}.rs"));
    if target != want || !target.starts_with(&root) {
        return Err(WorkerError::scope(format!(
            "write target escapes worktree: '{}'",
            target.display()
        )));
    }
    let code = ensure_serde_import(&ensure_derives(&code));
    std::fs::write(&target, code).map_err(WorkerError::io)?;
    Ok(target)
}

/// Make the worktree a coherent test crate for the generated unit.
///
/// The worktree is a disposable per-unit checkout; its inherited Cargo.toml
/// (if any) has repo-relative dep paths that break under worktrees. We
/// write a minimal crate: absolute organelle-core path, lib.rs declaring
/// the generated module. All writes scope-checked to the worktree.
///
/// `deps` (OQ-1 fix) are the work-order-declared extra dependencies,
/// rendered after the 8 defaults. Path deps are validated at render
/// time (absolute, under the workspace, a crate); a bad dep fails
/// crate setup with the reason named.
pub fn setup_test_crate(
    roots: &WorktreeRoot,
    worktree_root: &str,
    unit_id: &str,
    deps: &[DepSpec],
) -> Result<()> {
    let root = worktree::scoped(roots, Path::new(worktree_root))?;
    // Sanitize unit_id to a valid Rust module name (hyphens -> underscores).
    let mod_name = unit_id.replace('-', "_");
    let alnum_ok = mod_name
        .replace('_', "")
        .chars()
        .all(|c| c.is_ascii_alphanumeric());
    let first_ok = mod_name
        .chars()
        .next()
        .map(|c| c.is_ascii_alphabetic())
        .unwrap_or(false);
    if !alnum_ok || !first_ok {
        return Err(WorkerError::scope(format!(
            "unsafe unit_id for module: '{unit_id}'"
        )));
    }
    let core_path = "/home/hatch/workspace/organelle/core";
    let extra_deps = render_deps(deps).map_err(WorkerError::other)?;
    let cargo = format!(
        "[package]\n\
         name = \"{unit_id}-unit\"\n\
         version = \"0.1.0\"\n\
         edition = \"2021\"\n\
         \n\
         [dependencies]\n\
         organelle-core = {{ path = \"{core_path}\" }}\n\
         organelle-contracts = {{ path = \"/home/hatch/workspace/ingest-etl/organelle-contracts\" }}\n\
         serde = {{ version = \"1.0\", features = [\"derive\"] }}\n\
         serde_json = \"1.0\"\n\
         thiserror = \"2.0\"\n\
         sha2 = \"0.10\"\n\
         hex = \"0.4\"\n\
         rusqlite = {{ version = \"0.38\", features = [\"bundled\", \"backup\"] }}\n\
         {extra_deps}\
         \n\
         [lib]\n\
         path = \"src/lib.rs\"\n"
    );
    let lib_rs = format!("#[path = \"{unit_id}.rs\"]\npub mod {mod_name};\n");
    for (rel, content) in [("Cargo.toml", cargo), ("src/lib.rs", lib_rs)] {
        let target = worktree::realpath_lexical(&root.join(rel));
        let want = root.join(rel);
        if target != want || !target.starts_with(&root) {
            return Err(WorkerError::scope(format!(
                "crate setup escapes worktree: '{rel}'"
            )));
        }
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent).map_err(WorkerError::io)?;
        }
        std::fs::write(&target, content).map_err(WorkerError::io)?;
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

/// The job name is the worktree dir minus the trailing `-u{N}`
/// (Python: `re.sub(r"-u\\d+$", "", basename)`).
fn job_name_for(basename: &str) -> &str {
    if let Some(idx) = basename.rfind("-u") {
        let tail = &basename[idx + 2..];
        if !tail.is_empty() && tail.bytes().all(|b| b.is_ascii_digit()) {
            return &basename[..idx];
        }
    }
    basename
}

/// Run test_cmd in the worktree with a hard timeout.
///
/// Returns (exit_code, combined_output, timed_out). Kills the whole
/// process group on timeout so nothing lingers (exit code 124, like
/// Python's `TimeoutExpired` path).
pub fn run_tests(
    roots: &WorktreeRoot,
    test_cmd: &str,
    worktree_root: &str,
    timeout_secs: u64,
) -> Result<(i32, String, bool)> {
    let root = worktree::scoped(roots, Path::new(worktree_root))?;
    // Shared target dir, PER JOB (2026-11-18 wave-1 fix, corrected same
    // day): every worktree in one job compiles the same dep set, so one
    // target dir per job builds the dep tree once and reuses it for all
    // units in that job. Cargo serializes on the target-dir lock, which
    // also caps concurrent rustc load on this small VM. The target dir
    // MUST be per-job, not global: all jobs name their unit crates
    // u{N}-unit, and cargo fingerprints by name+version+deps (not source
    // content), so a GLOBAL shared dir made job B run job A's stale test
    // binary (RISK-16).
    let basename = root
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let job = job_name_for(&basename);
    let target_dir = match std::env::var("HOME") {
        Ok(h) => format!("{h}/workspace/organelle/factory/shared-target/{job}"),
        Err(_) => format!("~/workspace/organelle/factory/shared-target/{job}"),
    };
    // Python runs the command via /bin/bash with stderr redirected to
    // stdout; `exec 2>&1` reproduces that merge inside the shell.
    let mut cmd = Command::new("/bin/bash");
    cmd.arg("-c")
        .arg(format!("exec 2>&1; {test_cmd}"))
        .current_dir(&root)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .env("CARGO_TARGET_DIR", target_dir);
    // Own process group, so a timeout kill can take the whole tree
    // (Python: start_new_session=True; setpgid is equivalent for killpg).
    cmd.process_group(0);
    let mut child = cmd.spawn().map_err(WorkerError::io)?;
    let mut stdout = child.stdout.take().ok_or_else(|| {
        WorkerError::io_msg("could not capture test stdout")
    })?;
    // Drain stdout on a thread while waiting (Python's communicate() does
    // the same); otherwise a chatty build fills the pipe and deadlocks.
    let reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stdout.read_to_end(&mut buf);
        String::from_utf8_lossy(&buf).into_owned()
    });
    let deadline = Instant::now() + Duration::from_secs(timeout_secs.max(1));
    let mut timed_out = false;
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) => {
                if Instant::now() >= deadline {
                    timed_out = true;
                    // Kill the whole process group first, then the child.
                    unsafe {
                        libc::kill(-(child.id() as i32), libc::SIGKILL);
                    }
                    let _ = child.kill();
                    let _ = child.wait();
                    break;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(e) => return Err(WorkerError::io(e)),
        }
    }
    let status = child.wait().map_err(WorkerError::io)?;
    let out = reader.join().unwrap_or_default();
    let code = if timed_out {
        124
    } else if let Some(c) = status.code() {
        c
    } else {
        use std::os::unix::process::ExitStatusExt;
        status.signal().map(|s| -(s as i32)).unwrap_or(-1)
    };
    Ok((code, out, timed_out))
}

pub fn tail_lines(text: &str, n: usize) -> Vec<String> {
    let lines: Vec<&str> = text.lines().collect();
    let start = lines.len().saturating_sub(n);
    lines[start..].iter().map(|s| s.to_string()).collect()
}

/// Prompt for the single bounded repair round: same constraints as the
/// original prompt, plus the failed code and its test output. The model
/// fixes ONLY the errors; everything else stays identical.
pub fn build_repair_prompt(
    assignment: &Assignment,
    code: &str,
    test_tail: &[String],
) -> Result<String> {
    let base = build_prompt(assignment)?;
    // 60 lines, not 20: with 20 the repair model only saw the error summary
    // (phase-11 u5: the E0119/E0277 headers scrolled above the window, so
    // the repair had nothing actionable to fix).
    let start = test_tail.len().saturating_sub(60);
    let tail = test_tail[start..].join("\n");
    Ok(format!(
        "{base}\n\nREPAIR ROUND (one attempt — fix the errors, do not rewrite):\n\
         The code below FAILED its tests. Fix ONLY the errors shown in the \
         test output. Return the COMPLETE corrected file as bare Rust code \
         (no markdown fences). Keep every passing part identical; do not \
         rename types, change the public API, or drop tests.\n\n\
         --- FAILED CODE ---\n{code}\n\n\
         --- TEST OUTPUT (last lines) ---\n{tail}\n"
    ))
}

// ---------------------------------------------------------------------------
// Assignment execution
// ---------------------------------------------------------------------------

fn truncate_chars(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}

fn round3(x: f64) -> f64 {
    (x * 1000.0).round() / 1000.0
}

fn new_receipt(assignment: &Assignment) -> Map<String, Value> {
    let mut receipt = Map::new();
    receipt.insert(
        "unit_id".to_string(),
        Value::String(assignment.unit_id.clone()),
    );
    receipt.insert(
        "provider".to_string(),
        Value::String(assignment.provider.clone()),
    );
    receipt.insert(
        "valence".to_string(),
        Value::String("Negative".to_string()),
    );
    receipt.insert("artifacts".to_string(), Value::Array(Vec::new()));
    receipt.insert("test_pass".to_string(), Value::Bool(false));
    receipt.insert("test_tail".to_string(), Value::Array(Vec::new()));
    // H5 (2026-11-19): the FIRST test run's tail, kept alongside
    // `test_tail` (the LAST run's tail) so repair efficacy — errors
    // before vs after the repair round — is measurable from the receipt.
    // Set after the first test run; stays empty when no test ran.
    receipt.insert("test_tail_first".to_string(), Value::Array(Vec::new()));
    receipt.insert(
        "elapsed_secs".to_string(),
        Value::Number(serde_json::Number::from_f64(0.0).unwrap()),
    );
    receipt.insert(
        "repair_attempts".to_string(),
        Value::Number(serde_json::Number::from(0)),
    );
    // Provenance: carry the genesis input hash from the assignment into
    // the receipt.
    if let Some(h) = &assignment.input_hash {
        receipt.insert("input_hash".to_string(), Value::String(h.clone()));
    }
    receipt
}

fn set_elapsed(receipt: &mut Map<String, Value>, t0: Instant) {
    let secs = round3(t0.elapsed().as_secs_f64());
    receipt.insert(
        "elapsed_secs".to_string(),
        Value::Number(serde_json::Number::from_f64(secs).unwrap()),
    );
}

fn set_tail(receipt: &mut Map<String, Value>, lines: Vec<String>) {
    receipt.insert(
        "test_tail".to_string(),
        Value::Array(lines.into_iter().map(Value::String).collect()),
    );
}

fn set_first_tail(receipt: &mut Map<String, Value>, lines: Vec<String>) {
    receipt.insert(
        "test_tail_first".to_string(),
        Value::Array(lines.into_iter().map(Value::String).collect()),
    );
}

/// Typedness verification (OQ-1 fix, part 3): read the unit's current
/// source from the worktree and assert it references `organelle_typed`
/// and implements `TypedOrganelle`. Records the outcome in the receipt
/// (`typedness`: "ok" or "failed: <msg>") and, on failure, appends the
/// error to the tail (so the repair prompt sees it). Idempotent: a
/// repeated failure appends the error only once. Fail-closed: an
/// unreadable source is a failure, never a pass.
fn verify_unit_typedness(
    roots: &WorktreeRoot,
    assignment: &Assignment,
    receipt: &mut Map<String, Value>,
    tail: &mut Vec<String>,
) -> bool {
    let read: std::result::Result<String, String> = (|| {
        let root = worktree::scoped(roots, Path::new(&assignment.worktree))
            .map_err(|e| e.0)?;
        let src = root.join("src").join(format!("{}.rs", assignment.unit_id));
        std::fs::read_to_string(&src).map_err(|e| e.to_string())
    })();
    let outcome: std::result::Result<(), String> = match read {
        Ok(source) => check_typedness(&source),
        Err(e) => Err(format!(
            "typedness check failed: cannot read unit source: {e}"
        )),
    };
    match outcome {
        Ok(()) => {
            receipt.insert(
                "typedness".to_string(),
                Value::String("ok".to_string()),
            );
            true
        }
        Err(msg) => {
            receipt.insert(
                "typedness".to_string(),
                Value::String(format!("failed: {msg}")),
            );
            if !tail.iter().any(|l| l.contains("typedness check failed")) {
                tail.push(msg);
                set_tail(receipt, tail.clone());
            }
            false
        }
    }
}

/// Run one assignment with the real provider adapters.
pub fn run_assignment(assignment: &Assignment) -> Value {
    match WorktreeRoot::detect() {
        Ok(roots) => run_assignment_with(assignment, &roots, &adapters::get),
        Err(e) => {
            let t0 = Instant::now();
            let mut receipt = new_receipt(assignment);
            set_tail(
                &mut receipt,
                vec![format!("scope-enforced write rejected: {e}")],
            );
            set_elapsed(&mut receipt, t0);
            Value::Object(receipt)
        }
    }
}

/// Run one assignment. `get_adapter` is injectable so tests can substitute
/// a mock (Python monkeypatched `worker.get_adapter`); `roots` is
/// injectable so tests can use a temp repo instead of the factory root.
pub fn run_assignment_with(
    assignment: &Assignment,
    roots: &WorktreeRoot,
    get_adapter: &dyn Fn(&str) -> std::result::Result<Box<dyn Generator>, String>,
) -> Value {
    let t0 = Instant::now();
    let unit_id = assignment.unit_id.clone();
    let timeout_secs = assignment.timeout_secs.max(1) as u64;
    // Self-bounding budget (2026-11-18 wave-1 fix): the scheduler kills the
    // whole worker at timeout_secs, so every step takes only the time left
    // in the budget — the worker always exits on its own, with a receipt,
    // instead of being killed mid-test with nothing written.
    let deadline = t0 + Duration::from_secs(timeout_secs);
    let remaining = || {
        let left = deadline.saturating_duration_since(Instant::now());
        left.as_secs().max(1)
    };
    let max_tokens = assignment.max_tokens;
    let mut receipt = new_receipt(assignment);

    // 1. Generate.
    let adapter = match get_adapter(&assignment.provider) {
        Ok(a) => a,
        Err(e) => {
            // Python: KeyError str() is repr(), hence the quotes.
            set_tail(&mut receipt, vec![format!("unknown provider: \"{e}\"")]);
            set_elapsed(&mut receipt, t0);
            return Value::Object(receipt);
        }
    };
    let prompt = match build_prompt(assignment) {
        Ok(p) => p,
        Err(e) => {
            // Divergence: the Python crashes here (uncaught OSError, no
            // receipt). A Negative receipt keeps the unit's evidence.
            set_tail(
                &mut receipt,
                vec![truncate_chars(
                    &format!("generate failed: {}: {}", e.py_type, e.message),
                    2000,
                )],
            );
            set_elapsed(&mut receipt, t0);
            return Value::Object(receipt);
        }
    };
    let code = match adapter.generate(&prompt, max_tokens, remaining()) {
        Ok(c) => c,
        Err(e) => {
            set_tail(
                &mut receipt,
                vec![truncate_chars(
                    &format!("generate failed: {}: {}", e.py_type(), e.message),
                    2000,
                )],
            );
            set_elapsed(&mut receipt, t0);
            return Value::Object(receipt);
        }
    };
    if code.trim().is_empty() {
        set_tail(&mut receipt, vec!["generate returned empty code".to_string()]);
        set_elapsed(&mut receipt, t0);
        return Value::Object(receipt);
    }

    // 2. Write (scope-enforced).
    let written = match scoped_write(roots, &assignment.worktree, &unit_id, &code) {
        Ok(p) => p,
        Err(e) => {
            set_tail(
                &mut receipt,
                vec![truncate_chars(
                    &format!("scope-enforced write rejected: {}", e.message),
                    2000,
                )],
            );
            set_elapsed(&mut receipt, t0);
            return Value::Object(receipt);
        }
    };
    let generated_file = written
        .strip_prefix(worktree::realpath_lexical(Path::new(&assignment.worktree)))
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|_| format!("src/{unit_id}.rs"));
    receipt.insert(
        "generated_file".to_string(),
        Value::String(generated_file),
    );

    // 2b. Make the worktree a coherent test crate (absolute dep paths,
    // lib.rs declaring the generated module; declared extra deps ride
    // alongside the 8 defaults — OQ-1 fix).
    if let Err(e) = setup_test_crate(roots, &assignment.worktree, &unit_id, &assignment.deps) {
        set_tail(
            &mut receipt,
            vec![truncate_chars(
                &format!("crate setup failed: {}", e.message),
                2000,
            )],
        );
        set_elapsed(&mut receipt, t0);
        return Value::Object(receipt);
    }

    // 3. Test with hard timeout.
    let (mut exit_code, mut output, mut timed_out) =
        match run_tests(roots, &assignment.test_cmd, &assignment.worktree, remaining()) {
            Ok(t) => t,
            Err(e) => {
                // Unreachable in practice: _scoped already proved
                // containment in step 2; only a /bin/bash spawn failure
                // lands here (the Python would crash with a traceback).
                set_tail(
                    &mut receipt,
                    vec![truncate_chars(
                        &format!("test run failed: {}", e.message),
                        2000,
                    )],
                );
                set_elapsed(&mut receipt, t0);
                return Value::Object(receipt);
            }
        };
    receipt.insert(
        "exit_code".to_string(),
        Value::Number(serde_json::Number::from(exit_code as i64)),
    );
    receipt.insert("timed_out".to_string(), Value::Bool(timed_out));
    let mut tail = tail_lines(&output, 60);
    set_tail(&mut receipt, tail.clone());
    // H5: snapshot the first run's tail before any repair run overwrites
    // `test_tail`.
    set_first_tail(&mut receipt, tail.clone());
    let mut test_pass = exit_code == 0 && !timed_out;
    // 3a. Typedness check (OQ-1 fix): a typed unit's code must reference
    // organelle_typed and implement TypedOrganelle. A green test run on
    // a plain stub is NOT a pass — it feeds the repair loop like any
    // other failure (the error lands in the tail the repair prompt sees).
    if assignment.typed {
        let typed_ok = verify_unit_typedness(roots, assignment, &mut receipt, &mut tail);
        test_pass = test_pass && typed_ok;
    }
    receipt.insert("test_pass".to_string(), Value::Bool(test_pass));

    // 3b. Bounded repair: ONE attempt, same provider, compiler/test errors
    // fed back. Skipped on timeout (a hung test is not a code error to fix)
    // and when less than 180s of budget remains (a repair needs a generate
    // plus a test run; starting one that cannot finish wastes the receipt).
    // Best-effort by design: ANY repair failure leaves the original failure
    // receipt intact, so a repair bug can never lose a unit's result.
    if !test_pass && !timed_out && remaining() > 180 {
        let repair_result: std::result::Result<(), WorkerError> = (|| {
            let current = std::fs::read_to_string(&written).map_err(WorkerError::io)?;
            let repair_prompt = build_repair_prompt(assignment, &current, &tail)?;
            let fixed = adapter
                .generate(&repair_prompt, max_tokens, remaining())
                .map_err(WorkerError::adapter)?;
            receipt.insert(
                "repair_attempts".to_string(),
                Value::Number(serde_json::Number::from(1)),
            );
            if !fixed.trim().is_empty() {
                scoped_write(roots, &assignment.worktree, &unit_id, &fixed)?;
                let (code2, out2, timed2) = run_tests(
                    roots,
                    &assignment.test_cmd,
                    &assignment.worktree,
                    remaining(),
                )?;
                exit_code = code2;
                output = out2;
                timed_out = timed2;
                receipt.insert(
                    "exit_code".to_string(),
                    Value::Number(serde_json::Number::from(exit_code as i64)),
                );
                receipt.insert("timed_out".to_string(), Value::Bool(timed_out));
                tail = tail_lines(&output, 60);
                set_tail(&mut receipt, tail.clone());
                test_pass = exit_code == 0 && !timed_out;
                receipt.insert("test_pass".to_string(), Value::Bool(test_pass));
                receipt.insert(
                    "repair_outcome".to_string(),
                    Value::String(
                        if test_pass {
                            "fixed".to_string()
                        } else {
                            "still_failing".to_string()
                        },
                    ),
                );
            } else {
                receipt.insert(
                    "repair_outcome".to_string(),
                    Value::String("empty_repair".to_string()),
                );
            }
            Ok(())
        })();
        if let Err(e) = repair_result {
            receipt.insert(
                "repair_attempts".to_string(),
                Value::Number(serde_json::Number::from(1)),
            );
            // H1 (2026-11-19): record the error MESSAGE, not just the
            // exception type — a bare `repair_error: AdapterError` is
            // unroutable (550b attempt-1 repair failure). Format matches
            // the generate-failure arm; empty message falls back to the
            // bare type so the value never ends in a dangling colon.
            let detail = if e.message.is_empty() {
                e.py_type.to_string()
            } else {
                format!("{}: {}", e.py_type, truncate_chars(&e.message, 500))
            };
            receipt.insert(
                "repair_outcome".to_string(),
                Value::String(format!("repair_error: {detail}")),
            );
        }
    }

    // 3c. Re-verify typedness after any repair: the repair rewrote the
    // code, so the first check's verdict is stale. (Idempotent when no
    // repair ran — same source, same verdict, no duplicate tail line.)
    if assignment.typed {
        let typed_ok = verify_unit_typedness(roots, assignment, &mut receipt, &mut tail);
        test_pass = test_pass && typed_ok;
        receipt.insert("test_pass".to_string(), Value::Bool(test_pass));
    }

    // 4. Collect artifacts — ONLY the files the worker wrote for this
    // unit (H2, 2026-11-19). The full-worktree walk listed the entire
    // factory checkout (101 files) as "artifacts" of a 1-file unit.
    match worktree::collect_unit(roots, Path::new(&assignment.worktree), &unit_id) {
        Ok(artifacts) => {
            let artifacts: Vec<Value> = artifacts
                .into_iter()
                .map(|a: Artifact| {
                    serde_json::json!({"path": a.path, "sha256": a.sha256})
                })
                .collect();
            receipt.insert("artifacts".to_string(), Value::Array(artifacts));
        }
        Err(e) => {
            // NOTE: like the Python, this returns BEFORE the valence flip:
            // a passing test with a collect failure stays Negative.
            let mut tail2 = tail.clone();
            tail2.push(truncate_chars(
                &format!("collect failed: {}", e.0),
                500,
            ));
            set_tail(&mut receipt, tail2);
            set_elapsed(&mut receipt, t0);
            return Value::Object(receipt);
        }
    }

    if test_pass {
        receipt.insert(
            "valence".to_string(),
            Value::String("Positive".to_string()),
        );
    }
    set_elapsed(&mut receipt, t0);
    Value::Object(receipt)
}

/// Serialize a receipt exactly like the Python:
/// `json.dump(receipt, f, indent=2, sort_keys=True)` + trailing newline.
/// (Keys sort because `serde_json::Map` is a `BTreeMap`.)
pub fn receipt_json(receipt: &Value) -> String {
    let mut s = serde_json::to_string_pretty(receipt).unwrap_or_else(|_| "{}".to_string());
    s.push('\n');
    s
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::typed::DepSource;

    const TYPED_CODE: &str = r#"
use organelle_typed::{TypedOrganelle, TypedOutcome, TypedError, OrganelleManifestV1, EnvironmentCapsule};
use organelle_host::HostRef;
pub struct ProbeAdapter;
impl ProbeAdapter { pub fn new() -> Self { Self } }
impl TypedOrganelle for ProbeAdapter {
    type Input = ProbeInput;
    type Output = ProbeOutput;
    fn manifest_v1(&self) -> OrganelleManifestV1 { manifest_v1() }
    fn handle_typed(&self, _c: &EnvironmentCapsule, _h: &dyn HostRef, _op: &str, _i: ProbeInput) -> Result<TypedOutcome<ProbeOutput>, TypedError> { todo!() }
}
"#;

    const STUB_CODE: &str = r#"
use organelle_core::{Layer, MutationClass, Organelle, OrganelleError, TypeRef, TypedValue};
pub struct ProbeAdapter;
impl Organelle for ProbeAdapter {
    fn name(&self) -> &str { "probe" }
    fn layer(&self) -> Layer { Layer::Global }
    fn mutation_class(&self) -> MutationClass { MutationClass::ReadOnly }
    fn inputs(&self) -> Vec<TypeRef> { vec![] }
    fn outputs(&self) -> Vec<TypeRef> { vec![] }
    fn execute(&self, _i: &[TypedValue]) -> Result<Vec<TypedValue>, OrganelleError> { Ok(vec![]) }
}
"#;

    struct MockGenerator {
        code: String,
    }

    impl Generator for MockGenerator {
        fn generate(
            &self,
            _prompt: &str,
            _max_tokens: i64,
            _timeout_secs: u64,
        ) -> std::result::Result<String, AdapterError> {
            Ok(self.code.clone())
        }
    }

    fn typed_assignment(worktree: &Path, typed: bool) -> Assignment {
        Assignment {
            unit_id: "u1".to_string(),
            goal: "Typed probe adapter".to_string(),
            struct_name: "ProbeAdapter".to_string(),
            trait_skeleton: "skeleton".to_string(),
            type_refs: TypeRefs {
                inputs: vec!["%global:Text".to_string()],
                outputs: vec!["%global:Text".to_string()],
            },
            worktree: worktree.display().to_string(),
            provider: "mock".to_string(),
            timeout_secs: 1200,
            // No real cargo: the tests prove the typedness gate, not
            // compilation (compilation is proven by the assembly test
            // and the live probe). `true` exits 0 — a green test run.
            test_cmd: "true".to_string(),
            max_tokens: 1000,
            input_hash: None,
            typed,
            deps: vec![DepSpec {
                name: "organelle-typed".to_string(),
                source: DepSource::Path(
                    "/home/hatch/workspace/organelles/crates/organelle-typed".to_string(),
                ),
            }],
        }
    }

    fn run_with_mock(assignment: &Assignment, roots: &WorktreeRoot, code: &str) -> Value {
        let code = code.to_string();
        run_assignment_with(assignment, roots, &|_| {
            Ok(Box::new(MockGenerator { code: code.clone() }) as Box<dyn Generator>)
        })
    }

    /// The OQ-1 green-stub hole, closed at the worker: a typed unit
    /// whose code is a plain stub FAILS (Negative, test_pass=false,
    /// typedness error named) even though its test command exits 0.
    #[test]
    fn typed_stub_fails_despite_green_tests() {
        let dir = tempfile::tempdir().unwrap();
        let roots = WorktreeRoot::for_repo(dir.path());
        let wt = dir.path().join("worktrees/u1");
        std::fs::create_dir_all(&wt).unwrap();
        let assignment = typed_assignment(&wt, true);

        let receipt = run_with_mock(&assignment, &roots, STUB_CODE);
        assert_eq!(receipt["valence"], Value::String("Negative".to_string()));
        assert_eq!(receipt["test_pass"], Value::Bool(false));
        let typedness = receipt["typedness"].as_str().unwrap_or("");
        assert!(typedness.contains("typedness check failed"), "{typedness}");
        // The repair loop ran (the failure is repairable) and the stub
        // came back a stub.
        assert_eq!(receipt["repair_attempts"], Value::Number(1.into()));
    }

    /// A typed unit with real typed references passes the gate.
    #[test]
    fn typed_unit_with_references_passes() {
        let dir = tempfile::tempdir().unwrap();
        let roots = WorktreeRoot::for_repo(dir.path());
        let wt = dir.path().join("worktrees/u1");
        std::fs::create_dir_all(&wt).unwrap();
        let assignment = typed_assignment(&wt, true);

        let receipt = run_with_mock(&assignment, &roots, TYPED_CODE);
        assert_eq!(receipt["valence"], Value::String("Positive".to_string()));
        assert_eq!(receipt["test_pass"], Value::Bool(true));
        assert_eq!(receipt["typedness"], Value::String("ok".to_string()));
        // The test crate got the declared dep.
        let cargo = std::fs::read_to_string(wt.join("Cargo.toml")).unwrap();
        assert!(cargo.contains("organelle-typed"));
    }

    /// An untyped unit is unaffected by the typedness gate (no
    /// `typedness` field, plain stub passes).
    #[test]
    fn untyped_unit_unaffected() {
        let dir = tempfile::tempdir().unwrap();
        let roots = WorktreeRoot::for_repo(dir.path());
        let wt = dir.path().join("worktrees/u1");
        std::fs::create_dir_all(&wt).unwrap();
        let assignment = typed_assignment(&wt, false);

        let receipt = run_with_mock(&assignment, &roots, STUB_CODE);
        assert_eq!(receipt["valence"], Value::String("Positive".to_string()));
        assert_eq!(receipt["test_pass"], Value::Bool(true));
        assert!(receipt.get("typedness").is_none());
    }

    #[test]
    fn typed_prompt_names_typed_trait_and_deps() {
        let wt = PathBuf::from("/x/worktrees/u1");
        let assignment = typed_assignment(&wt, true);
        let prompt = build_prompt(&assignment).unwrap();
        assert!(prompt.contains("TYPED organelle"));
        assert!(prompt.contains("organelle_typed::TypedOrganelle"));
        assert!(prompt.contains("organelle-typed"));
        assert!(prompt.contains("pub fn new() -> Self"));
        assert!(prompt.contains("manifests/<codon>.v1.json"));
        assert!(!prompt.contains("MUST be a unit struct"));
        // r3 probe fix: the real test-side API is pinned (no
        // `dispatch_typed`, no `EnvironmentCapsule::default()`,
        // `host.as_ref()` for the &dyn HostRef).
        assert!(prompt.contains("InvocationEnvelope::native"));
        assert!(prompt.contains("NO `dispatch_typed`"));
        assert!(prompt.contains("from_context"));
        assert!(prompt.contains("host.as_ref()"));

        let plain = typed_assignment(&wt, false);
        let prompt = build_prompt(&plain).unwrap();
        assert!(prompt.contains("organelle_core::Organelle"));
        assert!(!prompt.contains("TYPED organelle"));
    }

    #[test]
    fn load_assignment_parses_typed_fields_with_defaults() {
        let dir = tempfile::tempdir().unwrap();
        // Old assignment JSON (no typed/deps) → defaults.
        let old = dir.path().join("old.json");
        std::fs::write(
            &old,
            r#"{"unit_id":"u1","goal":"g","struct_name":"S","trait_skeleton":"t","type_refs":{"inputs":[],"outputs":[]},"worktree":"/x","provider":"deepseek","timeout_secs":60,"test_cmd":"cargo test"}"#,
        )
        .unwrap();
        let a = load_assignment(&old).unwrap();
        assert!(!a.typed);
        assert!(a.deps.is_empty());
        // New assignment JSON with typed/deps.
        let new = dir.path().join("new.json");
        std::fs::write(
            &new,
            r#"{"unit_id":"u1","goal":"g","struct_name":"S","trait_skeleton":"t","type_refs":{"inputs":[],"outputs":[]},"worktree":"/x","provider":"deepseek","timeout_secs":60,"test_cmd":"cargo test","typed":true,"deps":[{"name":"organelle-typed","source":{"path":"/home/hatch/workspace/organelles/crates/organelle-typed"}}]}"#,
        )
        .unwrap();
        let a = load_assignment(&new).unwrap();
        assert!(a.typed);
        assert_eq!(a.deps.len(), 1);
        assert_eq!(a.deps[0].name, "organelle-typed");
    }

    #[test]
    fn setup_test_crate_renders_deps_and_rejects_bad_ones() {
        let dir = tempfile::tempdir().unwrap();
        let roots = WorktreeRoot::for_repo(dir.path());
        let wt = dir.path().join("worktrees/u1");
        std::fs::create_dir_all(&wt).unwrap();
        let wt_s = wt.display().to_string();
        let good = vec![DepSpec {
            name: "organelle-typed".to_string(),
            source: DepSource::Path(
                "/home/hatch/workspace/organelles/crates/organelle-typed".to_string(),
            ),
        }];
        setup_test_crate(&roots, &wt_s, "u1", &good).unwrap();
        let cargo = std::fs::read_to_string(wt.join("Cargo.toml")).unwrap();
        assert!(cargo.contains("organelle-typed = { path = "));
        assert!(cargo.contains("organelle-core = { path = "));

        let bad = vec![DepSpec {
            name: "evil".to_string(),
            source: DepSource::Path("/etc".to_string()),
        }];
        assert!(setup_test_crate(&roots, &wt_s, "u1", &bad).is_err());
    }

    /// rusqlite::Connection is not Clone or Serialize (2026-11-20,
    /// lost-tech wave 4 J5-u1 failed 3x across two providers: the
    /// guard upgraded the store's derive to the full set because
    /// `Connection` was not a marker — the FB6-U1 failure mode, one
    /// more type). A Connection holder keeps Debug only, whether the
    /// provider wrote the full derive or none at all.
    #[test]
    fn connection_holder_downgrades_to_debug_only() {
        let full = "use rusqlite::Connection;\n#[derive(Debug, Clone, Serialize, Deserialize)]\npub struct PainHuntStore {\n    conn: Connection,\n}\n";
        let out = ensure_derives(full);
        assert!(out.contains("#[derive(Debug)]"), "{out}");
        assert!(
            !out.contains("#[derive(Debug, Clone, Serialize, Deserialize)]"),
            "{out}"
        );
        let bare = "use rusqlite::Connection;\npub struct Store {\n    conn: Connection,\n}\n";
        let out2 = ensure_derives(bare);
        assert!(out2.contains("#[derive(Debug)]"), "{out2}");
        assert!(!out2.contains("Clone, Serialize, Deserialize"), "{out2}");
        // A marker-free struct still gets the full derive (no regression).
        let plain = "#[derive(Debug)]\npub struct Observation {\n    pub id: i64,\n}\n";
        let out3 = ensure_derives(plain);
        assert!(
            out3.contains("#[derive(Debug, Clone, Serialize, Deserialize)]"),
            "{out3}"
        );
    }
}
