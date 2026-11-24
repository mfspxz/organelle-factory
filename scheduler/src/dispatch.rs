//! Dispatcher: FIFO queue → isolated worktrees → headless LLM workers.
//!
//! For each pending unit (up to `parallel` at a time):
//! 1. create an isolated worktree under `<workdir>/worktrees/<unit-id>`
//!    (via the `factory-worker` binary's `worktree create` subcommand,
//!    else `git worktree`, else a plain directory — never destructive,
//!    never outside workdir);
//! 2. write `assignment.json`: the bounded prompt envelope;
//! 3. invoke the Rust `factory-worker` binary (`--assignment … --out …`)
//!    as a subprocess with a hard timeout;
//! 4. read the receipt JSON, validate artifact paths, update `state.json`.
//!
//! The worker is 100% Rust (TASK 4 Phase E port of `workers/worker.py`).
//! There is no Python fallback: `resolve_worker` finds the `factory-worker`
//! binary next to this scheduler binary (same target dir/profile) and
//! refuses to dispatch without it.
//!
//! Provider rotation is strict round-robin across
//! `[deepseek, nvidia, gemini]` in FIFO dispatch order — deterministic.
//!
//! `FACTORY_PROVIDERS` (comma-separated subset, e.g. `deepseek,nvidia`)
//! restricts the rotation to the named providers, in the order given.
//! Determinism holds given the flag value: the effective list is a pure
//! function of the environment, and every unit's assignment and receipt
//! record the provider actually used. Unset, empty, or all-unknown values
//! fall back to the full list. Added 2026-11-18 (ETL programme WO-002):
//! a dead lane otherwise fails 1 in 3 units and blocks assembly.

use crate::partition::WorkUnit;
use crate::state::{FactoryState, UnitStatus};
use crate::typed::DepSpec;
use crate::{io_err, FactoryError, Result};
use organelle_core::Layer;
use serde::{Deserialize, Serialize};
use std::os::unix::process::CommandExt;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// Providers in rotation order. Round-robin, deterministic.
pub const PROVIDERS: [&str; 3] = ["deepseek", "nvidia", "gemini"];

/// Default hard timeout for one worker invocation (20 minutes). Raised from
/// 600 on 2026-11-18: wave 1 showed a 600s cap starves units when many
/// worktrees compile concurrently (load 81, every unit timed out).
pub const DEFAULT_UNIT_TIMEOUT_SECS: u64 = 1200;

#[derive(Debug, Clone)]
pub struct DispatchConfig {
    pub workdir: PathBuf,
    /// Max concurrent worker subprocesses. Must be >= 1.
    pub parallel: usize,
    pub unit_timeout_secs: u64,
    /// Command run inside the worker to test its output (recorded in the
    /// assignment; the worker itself runs it). Default: `cargo test`.
    pub test_cmd: String,
    /// Override for the worker binary path (tests use a fake). When None,
    /// resolved as `factory-worker` next to this scheduler binary, then
    /// `<workdir>/../scheduler/target/{release,debug}/factory-worker`.
    pub worker_script: Option<PathBuf>,
    /// Override for the worktree helper binary (tests use a fake). Invoked
    /// as `<bin> worktree create <path>`. When None, the resolved worker
    /// binary is used.
    pub worktree_script: Option<PathBuf>,
    /// Provenance: sha256 hex of the raw work-order bytes. Copied into every
    /// assignment.json as `input_hash`; the worker layer carries it into each
    /// unit receipt. None when the run wasn't given `--input-hash`.
    pub input_hash: Option<String>,
}

impl DispatchConfig {
    pub fn new(workdir: PathBuf) -> Self {
        Self {
            workdir,
            parallel: 1,
            unit_timeout_secs: DEFAULT_UNIT_TIMEOUT_SECS,
            test_cmd: "cargo test".to_string(),
            worker_script: None,
            worktree_script: None,
            input_hash: None,
        }
    }
}

/// One file the worker produced, with its content hash (from the receipt).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Artifact {
    pub path: String,
    pub sha256: String,
}

/// What the worker reports back. Written by `factory-worker --out <receipt>`.
/// (Contract shared with the worker layer per organelle/STATUS.md.)
/// Extra fields the worker adds (test_tail, exit_code, …) are ignored.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkerReceipt {
    pub unit_id: String,
    pub provider: String,
    pub valence: String,
    pub artifacts: Vec<Artifact>,
    pub test_pass: bool,
    /// Float: the real worker emits fractional seconds (`round(..., 3)`).
    pub elapsed_secs: f64,
}

/// Outcome of dispatching one unit. Infallible by construction: every error
/// becomes a Failed outcome with a note, never a panic.
#[derive(Debug, Clone)]
pub struct UnitOutcome {
    pub unit_id: String,
    pub provider: String,
    pub status: UnitStatus,
    pub worktree: String,
    pub receipt_path: Option<String>,
    pub note: String,
}

/// Effective provider rotation: `FACTORY_PROVIDERS` subset when set and
/// non-empty after filtering to known names, else the full list.
/// Order follows the env value; duplicates are dropped.
pub fn providers() -> Vec<&'static str> {
    let raw = std::env::var("FACTORY_PROVIDERS").unwrap_or_default();
    let mut out: Vec<&'static str> = Vec::new();
    for name in raw.split(',') {
        let name = name.trim();
        if let Some(p) = PROVIDERS.iter().find(|p| **p == name) {
            if !out.contains(p) {
                out.push(p);
            }
        }
    }
    if out.is_empty() {
        PROVIDERS.to_vec()
    } else {
        out
    }
}

/// Pick the provider for the i-th unit dispatched in a round (0-based).
pub fn provider_for(i: usize) -> &'static str {
    let list = providers();
    list[i % list.len()]
}

// ---------------------------------------------------------------------------
// Path containment: nothing escapes the workdir.
// ---------------------------------------------------------------------------

/// Normalize a path lexically (resolve `.` / `..` without touching the fs).
fn normalize(p: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in p.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            _ => out.push(comp.as_os_str()),
        }
    }
    out
}

/// Join `rel` onto the canonical workdir and refuse if it escapes.
/// Returns the joined (not necessarily existing) path.
pub fn ensure_under(workdir: &Path, rel: &str) -> Result<PathBuf> {
    let base = workdir
        .canonicalize()
        .map_err(|e| io_err(workdir.display().to_string(), e))?;
    let joined = normalize(&base.join(rel));
    if !joined.starts_with(&base) {
        return Err(FactoryError::PathEscape(rel.to_string()));
    }
    Ok(joined)
}

/// Resolve a worker-reported artifact path and refuse worktree escapes.
/// The unit's worktree — created by the scheduler inside the factory sandbox —
/// is the trust boundary: relative paths resolve against it, absolute paths
/// must stay under it. (Worktrees live outside the job workdir by design,
/// so the workdir is NOT the right boundary here.)
pub fn resolve_artifact(workdir: &Path, worktree: &Path, p: &str) -> Result<PathBuf> {
    let wt_base = if worktree.is_absolute() {
        worktree.to_path_buf()
    } else {
        let base = workdir
            .canonicalize()
            .map_err(|e| io_err(workdir.display().to_string(), e))?;
        base.join(worktree)
    };
    let wt_base = wt_base
        .canonicalize()
        .map_err(|e| io_err(wt_base.display().to_string(), e))?;
    let candidate = Path::new(p);
    let joined = if candidate.is_absolute() {
        normalize(candidate)
    } else {
        normalize(&wt_base.join(candidate))
    };
    if !joined.starts_with(&wt_base) {
        return Err(FactoryError::PathEscape(p.to_string()));
    }
    Ok(joined)
}

/// Resolve a scheduler-side path (absolute or workdir-relative) and refuse
/// if it escapes the workdir. For worker-reported artifact paths use
/// [`resolve_artifact`] instead.
pub fn resolve_under(workdir: &Path, p: &str) -> Result<PathBuf> {
    let base = workdir
        .canonicalize()
        .map_err(|e| io_err(workdir.display().to_string(), e))?;
    let candidate = Path::new(p);
    let joined = if candidate.is_absolute() {
        normalize(candidate)
    } else {
        normalize(&base.join(candidate))
    };
    if !joined.starts_with(&base) {
        return Err(FactoryError::PathEscape(p.to_string()));
    }
    Ok(joined)
}

// ---------------------------------------------------------------------------
// Subprocess with hard timeout.
// ---------------------------------------------------------------------------

/// Run a command, capture output, kill it if it exceeds `timeout_secs`.
/// Returns (exit_success, FULL combined output).
pub fn run_cmd_timeout_full(
    argv: &[&str],
    cwd: &Path,
    timeout_secs: u64,
    extra_path: Option<&str>,
) -> Result<(bool, String)> {
    let (prog, args) = argv
        .split_first()
        .ok_or_else(|| FactoryError::Dispatch("empty command".into()))?;
    let mut cmd = Command::new(prog);
    cmd.args(args).current_dir(cwd);
    // Own process group, so a timeout kill can take the worker's whole
    // tree with it instead of orphaning builds (2026-11-18 wave 1:
    // killing only python3 left `cargo test` + rustc running, load 81).
    cmd.process_group(0);
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(add) = extra_path {
        let mut path = std::ffi::OsString::from(add);
        if let Some(cur) = std::env::var_os("PATH") {
            path.push(":");
            path.push(cur);
        }
        cmd.env("PATH", path);
    }
    let mut child = cmd
        .spawn()
        .map_err(|e| io_err((*prog).to_string(), e))?;

    let deadline = Duration::from_secs(timeout_secs.max(1));
    let start = Instant::now();
    let timed_out = loop {
        match child.try_wait().map_err(|e| io_err((*prog).to_string(), e))? {
            Some(_) => break false,
            None => {
                if start.elapsed() >= deadline {
                    // Kill the whole process group first (the worker's
                    // children, e.g. a spawned build), then the worker
                    // itself. The worker runs its test command in a new
                    // session, so its own timeout handling owns that
                    // subtree; this is the backstop for a hung worker.
                    unsafe {
                        libc::kill(-(child.id() as i32), libc::SIGKILL);
                    }
                    let _ = child.kill();
                    let _ = child.wait();
                    break true;
                }
                std::thread::sleep(Duration::from_millis(100));
            }
        }
    };
    if timed_out {
        return Err(FactoryError::Timeout(
            timeout_secs,
            format!("command `{prog}` exceeded its hard timeout"),
        ));
    }

    let mut out = child.wait_with_output().map_err(|e| io_err((*prog).to_string(), e))?;
    let mut combined = Vec::new();
    combined.append(&mut out.stdout);
    combined.push(b'\n');
    combined.append(&mut out.stderr);
    let text = String::from_utf8_lossy(&combined).into_owned();
    Ok((out.status.success(), text))
}

/// Last `n` lines of `s`. Full logs live in the worker's own files, not ours.
pub fn tail_lines(s: &str, n: usize) -> String {
    s.lines()
        .rev()
        .take(n)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect::<Vec<_>>()
        .join("\n")
}

/// Run a command with a hard timeout. Returns (exit_success, output_tail):
/// the last 40 lines of combined stdout+stderr.
pub fn run_cmd_timeout(
    argv: &[&str],
    cwd: &Path,
    timeout_secs: u64,
    extra_path: Option<&str>,
) -> Result<(bool, String)> {
    let (ok, full) = run_cmd_timeout_full(argv, cwd, timeout_secs, extra_path)?;
    Ok((ok, tail_lines(&full, 40)))
}

// ---------------------------------------------------------------------------
// Worktree isolation.
// ---------------------------------------------------------------------------

/// Path for a unit's worktree (deterministic, under workdir).
/// Factory worktrees sandbox root: `<factory>/worktrees/`, resolved
/// exe-relative from the scheduler binary
/// (`<factory>/scheduler/target/<profile>/organelle-factory` -> `<factory>/`).
/// This matches the worker layer's sandbox (`worktree.rs` `WORKTREES_ROOT`),
/// so the worker's scope checks accept scheduler-created worktrees.
/// Falls back to `<workdir>/worktrees` when the exe-relative root doesn't
/// look like the factory tree (e.g. under `cargo test`).
fn worktrees_root(workdir: &Path) -> PathBuf {
    if let Some(exe) = std::env::current_exe().ok() {
        if let Some(bin_dir) = exe.parent() {
            let root = bin_dir.join("../../../worktrees");
            // Sanity: the factory tree has workers/worker.py (archive) or
            // the scheduler crate alongside.
            if bin_dir.join("../../../workers/worker.py").exists()
                || bin_dir.join("../../../scheduler/Cargo.toml").exists()
            {
                return root;
            }
        }
    }
    workdir.join("worktrees")
}

pub fn worktree_path_for(workdir: &Path, unit_id: &str) -> Result<PathBuf> {
    let root = worktrees_root(workdir);
    // Namespace by job (workdir leaf) so concurrent jobs don't collide on u1..uN.
    let ns = workdir
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "job".to_string());
    // ensure_under canonicalizes the base: create the root first.
    std::fs::create_dir_all(&root).map_err(|e| io_err(root.display().to_string(), e))?;
    ensure_under(&root, &format!("{ns}-{unit_id}"))
}

/// Create the isolated worktree for a unit. Idempotent: an existing worktree
/// is reused, never destroyed. Methods, in order:
/// 1. explicit `worktree_script` override, or the resolved `factory-worker`
///    binary, invoked as `<bin> worktree create <path>`;
/// 2. `git worktree add` when the workdir is inside a git repository;
/// 3. plain directory creation.
pub fn create_worktree(cfg: &DispatchConfig, unit_id: &str) -> Result<PathBuf> {
    let dir = worktree_path_for(&cfg.workdir, unit_id)?;
    if dir.exists() {
        return Ok(dir);
    }
    // 1. worker layer's worktree helper (Rust binary).
    if let Some(helper) = resolve_worktree_helper(cfg) {
        let h_str = helper.to_string_lossy().into_owned();
        let d_str = dir.to_string_lossy().into_owned();
        let attempted = run_cmd_timeout(
            &[&h_str, "worktree", "create", &d_str],
            &cfg.workdir,
            60,
            None,
        );
        if attempted.is_ok() && dir.exists() {
            return Ok(dir);
        }
    }
    // 2. git worktree, when inside a git repository.
    if is_git_repo(&cfg.workdir) {
        let d_str = dir.to_string_lossy().into_owned();
        let attempted =
            run_cmd_timeout(&["git", "worktree", "add", &d_str], &cfg.workdir, 60, None);
        if attempted.is_ok() && dir.exists() {
            return Ok(dir);
        }
    }
    // 3. Plain directory. Never destructive: only creates.
    std::fs::create_dir_all(&dir).map_err(|e| io_err(dir.display().to_string(), e))?;
    Ok(dir)
}

/// The worktree helper binary: explicit override, else the resolved worker
/// binary. Returns None when no helper is available (callers fall through
/// to git/plain-dir creation).
fn resolve_worktree_helper(cfg: &DispatchConfig) -> Option<PathBuf> {
    if let Some(p) = &cfg.worktree_script {
        if p.exists() {
            return Some(p.clone());
        }
    }
    resolve_worker(cfg).ok()
}

fn is_git_repo(dir: &Path) -> bool {
    Command::new("git")
        .args(["rev-parse", "--is-inside-work-tree"])
        .current_dir(dir)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

// ---------------------------------------------------------------------------
// Assignment envelope.
// ---------------------------------------------------------------------------

#[derive(Debug, Serialize)]
struct AssignmentDoc {
    unit_id: String,
    goal: String,
    struct_name: String,
    trait_skeleton: String,
    type_refs: TypeRefsDoc,
    rules: Vec<String>,
    brief: String,
    worktree: String,
    provider: String,
    timeout_secs: u64,
    test_cmd: String,
    max_files: u32,
    max_lines: u32,
    /// Provenance: sha256 hex of the raw work-order bytes (from --input-hash).
    input_hash: Option<String>,
    /// True when this unit is a TYPED organelle (OQ-1 fix): the worker
    /// builds the typed prompt, injects the deps, and runs the
    /// typedness check.
    typed: bool,
    /// Extra dependencies for the unit's test crate (OQ-1 fix:
    /// WO-driven dep injection).
    deps: Vec<DepSpec>,
}

#[derive(Debug, Serialize)]
struct TypeRefsDoc {
    inputs: Vec<String>,
    outputs: Vec<String>,
}

/// The Rust skeleton the worker must fill in. Plain units get a
/// compiling `Organelle` impl with `todo!()` in `execute` (layer from
/// the first input type); typed units get the `TypedOrganelle`
/// skeleton following ref-typed-hash (manifest built in code,
/// `new()`, `handle_typed` with `todo!()`).
pub fn trait_skeleton(unit: &WorkUnit) -> String {
    if unit.typed {
        return typed_trait_skeleton(unit);
    }
    composed_trait_skeleton(unit)
}

/// The typed skeleton (OQ-1 fix): `TypedOrganelle` following
/// ref-typed-hash line for line — free `manifest_v1()`, a `new()`
/// constructor (the typed assembler builds units with
/// `<Struct>::new()`), `handle_typed` with `todo!()`, a
/// manifest-validation test, and a test that emits the checked-in
/// manifest JSON (derived from code, so no drift is possible).
pub fn typed_trait_skeleton(unit: &WorkUnit) -> String {
    format!(
        r#"use organelle_host::HostRef;
use organelle_manifest::{{Authority, Contract, MutationClass, OrganelleManifest, ReceiptPolicy, Transport, Valence, MANIFEST_SCHEMA_VERSION, RECEIPT_ALGORITHM}};
use organelle_typed::{{ClaimTruth, EnvironmentCapsule, OntologyDeclarations, OrganelleManifestV1, PayloadProvenance, TypedContract, TypedError, TypedOrganelle, TypedOutcome}};
use serde::{{Deserialize, Serialize}};

/// {struct_name}: {goal}
///
/// EXACT TYPE REFERENCE — use these shapes verbatim. Do NOT invent variants.
/// pub trait TypedOrganelle: Send + Sync {{
///     type Input: serde::de::DeserializeOwned;
///     type Output: Serialize;
///     fn manifest_v1(&self) -> OrganelleManifestV1;
///     fn handle_typed(&self, capsule: &EnvironmentCapsule, host: &dyn HostRef, op: &str, input: Self::Input) -> Result<TypedOutcome<Self::Output>, TypedError>;
/// }}
/// pub struct TypedOutcome<O> {{ pub output: O, pub truth: ClaimTruth, pub provenance: PayloadProvenance }}
/// ClaimTruth::proven(basis) / ::candidate(basis) / ::disproven(basis) — basis is never empty.
/// PayloadProvenance::computed_locally(&input_value, "codon@version").
/// TypedError::validation(msg) / ::not_found(msg) / ::denied(msg) / ::internal(msg).
/// GO terms must be in the GO-50 lock; domain/client arrays stay EMPTY
/// (no DO-25/CO-25 locks exist — non-empty bindings are refused).

/// Short codon for this organelle (set from the goal, e.g. "pb").
pub const CODON: &str = "TODO";
pub const VERSION: &str = "0.1.0";

/// Typed input. One input type per organelle; per-op fields are
/// optional here and required per-op in `handle_typed`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct {struct_name}Input {{
    // TODO: fields from the goal
}}

/// Typed output. One variant per op; untagged so each serializes as a
/// plain object matching its typed contract's `output_schema`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum {struct_name}Output {{
    // TODO: one variant per op
}}

/// The V1 manifest, built in code: the October base manifest embedded
/// unchanged, plus GO/DO/CO declarations plus one TypedContract per
/// base contract op (same set, no extras, no omissions).
pub fn manifest_v1() -> OrganelleManifestV1 {{
    // TODO: base manifest (schema "1", name, codon, version, authority,
    // transports, receipt_policy) + ontology GO terms + typed contracts
    // with output_schema per op.
    todo!("build the V1 manifest for {struct_name}")
}}

pub struct {struct_name};

impl {struct_name} {{
    pub fn new() -> Self {{
        Self
    }}
}}

impl TypedOrganelle for {struct_name} {{
    type Input = {struct_name}Input;
    type Output = {struct_name}Output;

    fn manifest_v1(&self) -> OrganelleManifestV1 {{
        manifest_v1()
    }}

    fn handle_typed(
        &self,
        _capsule: &EnvironmentCapsule,
        _host: &dyn HostRef,
        op: &str,
        input: Self::Input,
    ) -> Result<TypedOutcome<Self::Output>, TypedError> {{
        // TODO: implement goal {n}: {goal}
        let _ = input;
        let _ = op;
        todo!("implement {struct_name}")
    }}
}}

#[cfg(test)]
mod tests {{
    use super::*;
    use organelle_typed::{{LockRegistry, TypedDispatcher}};

    #[test]
    fn manifest_validates_against_locks() {{
        let locks = LockRegistry::with_go50();
        assert!(organelle_typed::validate_manifest_v1(&manifest_v1(), &locks).is_ok());
    }}

    #[test]
    fn dispatcher_smoke() {{
        let d = TypedDispatcher::new(
            organelle_host::Host::new(),
            LockRegistry::with_go50(),
        );
        d.register_typed({struct_name}::new())
            .expect("typed organelle must register");
        assert_eq!(d.typed_manifests().len(), 1);
    }}

    #[test]
    fn emit_checked_in_manifest() {{
        // The manifest JSON is DERIVED from code (no drift possible):
        // this test writes it for the assembler to carry through.
        // Write-temp-then-rename: the assembly test reads this dir
        // concurrently, and a rename is atomic where a direct write
        // could tear mid-read.
        let dir = std::path::Path::new("manifests");
        std::fs::create_dir_all(dir).unwrap();
        let json = serde_json::to_string_pretty(&manifest_v1()).unwrap();
        let tmp = dir.join(format!(".{{CODON}}.v1.json.tmp"));
        let dest = dir.join(format!("{{CODON}}.v1.json"));
        std::fs::write(&tmp, json).unwrap();
        std::fs::rename(&tmp, &dest).unwrap();
    }}
}}
"#,
        struct_name = unit.struct_name,
        goal = unit.goal_text,
        n = unit.goal_n,
    )
}

fn composed_trait_skeleton(unit: &WorkUnit) -> String {
    let layer = unit.inputs.first().map(|t| t.layer).unwrap_or(Layer::Global);
    let in_list = unit
        .inputs
        .iter()
        .map(|t| format!("TypeRef::new(Layer::{:?}, {:?})", t.layer, t.name))
        .collect::<Vec<_>>()
        .join(", ");
    let out_list = unit
        .outputs
        .iter()
        .map(|t| format!("TypeRef::new(Layer::{:?}, {:?})", t.layer, t.name))
        .collect::<Vec<_>>()
        .join(", ");
    format!(
        r#"use organelle_core::{{Layer, MutationClass, Organelle, OrganelleError, TypeRef, TypedValue}};

/// EXACT TYPE REFERENCE — use these shapes verbatim. Do NOT invent variants.
/// pub struct TypedValue {{ pub type_ref: TypeRef, pub data: serde_json::Value, pub hash: String }}
/// impl TypedValue {{ pub fn new(type_ref: TypeRef, data: serde_json::Value) -> Self }}
/// pub enum OrganelleError {{ MembraneRejected(String), ExecutionFailed(String), OutputInvalid(String), TypeMismatch {{ expected: String, got: String }} }}
/// To read text input: inputs[0].data.as_str().ok_or_else(|| OrganelleError::ExecutionFailed("expected string".into()))?
/// To emit text output: TypedValue::new(TypeRef::new(Layer::Global, "Text"), serde_json::json!(my_string))

/// {struct_name}: {goal}
pub struct {struct_name};

impl Organelle for {struct_name} {{
    fn name(&self) -> &str {{ "{kebab}" }}
    fn layer(&self) -> Layer {{ Layer::{layer:?} }}
    fn mutation_class(&self) -> MutationClass {{ MutationClass::ReadOnly }}
    fn inputs(&self) -> Vec<TypeRef> {{ vec![{in_list}] }}
    fn outputs(&self) -> Vec<TypeRef> {{ vec![{out_list}] }}
    fn execute(&self, inputs: &[TypedValue]) -> Result<Vec<TypedValue>, OrganelleError> {{
        // TODO: implement goal {n}: {goal}
        let _ = inputs;
        todo!("implement {struct_name}")
    }}
}}

#[cfg(test)]
mod tests {{
    use super::*;
    #[test]
    fn membrane_smoke() {{
        let o = {struct_name};
        let _ = (o.name(), o.layer(), o.mutation_class());
    }}
}}
"#,
        struct_name = unit.struct_name,
        goal = unit.goal_text,
        kebab = kebab_case(&unit.struct_name),
        layer = layer,
        in_list = in_list,
        out_list = out_list,
        n = unit.goal_n,
    )
}

fn kebab_case(s: &str) -> String {
    let mut out = String::new();
    for (i, c) in s.chars().enumerate() {
        if c.is_ascii_uppercase() {
            if i > 0 {
                out.push('-');
            }
            out.push(c.to_ascii_lowercase());
        } else {
            out.push(c);
        }
    }
    out
}

/// Write `assignment.json` into the unit's worktree.
pub fn write_assignment(
    cfg: &DispatchConfig,
    unit: &WorkUnit,
    provider: &str,
    rules: &[String],
    worktree: &Path,
    dest: &Path,
) -> Result<()> {
    let doc = AssignmentDoc {
        unit_id: unit.id.clone(),
        goal: unit.goal_text.clone(),
        struct_name: unit.struct_name.clone(),
        trait_skeleton: trait_skeleton(unit),
        type_refs: TypeRefsDoc {
            inputs: unit.inputs.iter().map(|t| t.to_string()).collect(),
            outputs: unit.outputs.iter().map(|t| t.to_string()).collect(),
        },
        rules: rules.to_vec(),
        brief: unit.brief(rules),
        worktree: worktree.display().to_string(),
        provider: provider.to_string(),
        timeout_secs: cfg.unit_timeout_secs,
        test_cmd: cfg.test_cmd.clone(),
        max_files: unit.constraints.max_files,
        max_lines: unit.constraints.max_lines,
        input_hash: cfg.input_hash.clone(),
        typed: unit.typed,
        deps: unit.deps.clone(),
    };
    let data = serde_json::to_string_pretty(&doc).map_err(|e| FactoryError::Json {
        path: dest.display().to_string(),
        source: e,
    })?;
    std::fs::write(dest, data).map_err(|e| io_err(dest.display().to_string(), e))?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Worker invocation.
// ---------------------------------------------------------------------------

/// Resolve the Rust `factory-worker` binary. No Python fallback: the
/// worker layer is 100% Rust (TASK 4 Phase E).
///
/// Order: explicit `worker_script` override; `$FACTORY_WORKER_BIN`;
/// `factory-worker` next to this scheduler binary (same target
/// dir/profile — the normal case); `<workdir>`-relative scheduler
/// target dirs (release, then debug).
fn resolve_worker(cfg: &DispatchConfig) -> Result<PathBuf> {
    if let Some(p) = &cfg.worker_script {
        if p.exists() {
            return Ok(p.clone());
        }
        return Err(FactoryError::WorkerUnavailable(format!(
            "configured worker binary not found: {}",
            p.display()
        )));
    }
    if let Ok(p) = std::env::var("FACTORY_WORKER_BIN") {
        if !p.is_empty() {
            let p = PathBuf::from(p);
            if p.exists() {
                return Ok(p);
            }
        }
    }
    let mut candidates: Vec<PathBuf> = Vec::new();
    // Next to this binary: <factory>/scheduler/target/<profile>/.
    if let Ok(exe) = std::env::current_exe() {
        if let Some(bin_dir) = exe.parent() {
            candidates.push(bin_dir.join("factory-worker"));
        }
    }
    for base in [&cfg.workdir, &cfg.workdir.join("..")] {
        candidates.push(base.join("scheduler/target/release/factory-worker"));
        candidates.push(base.join("scheduler/target/debug/factory-worker"));
    }
    candidates
        .into_iter()
        .find(|cand| cand.exists())
        .ok_or_else(|| {
            FactoryError::WorkerUnavailable(
                "no factory-worker binary next to the scheduler binary or under \
                 <workdir>/scheduler/target/{release,debug}/factory-worker; the \
                 Rust worker layer has not been built yet (cargo build in \
                 scheduler/) — the worker layer is 100% Rust, there is no \
                 Python fallback"
                    .into(),
            )
        })
}

/// Invoke the headless worker and read back its receipt.
pub fn run_worker(
    cfg: &DispatchConfig,
    assignment_path: &Path,
    receipt_path: &Path,
    unit_id: &str,
) -> Result<WorkerReceipt> {
    let worker = resolve_worker(cfg)?;
    let worker_s = worker.to_string_lossy().into_owned();
    let assign_s = assignment_path.to_string_lossy().into_owned();
    let out_s = receipt_path.to_string_lossy().into_owned();
    let cargo_bin = std::env::var("HOME")
        .map(|h| format!("{h}/.cargo/bin"))
        .unwrap_or_default();
    let (ok, tail) = run_cmd_timeout(
        &[
            &worker_s,
            "--assignment",
            &assign_s,
            "--out",
            &out_s,
        ],
        &cfg.workdir,
        cfg.unit_timeout_secs,
        Some(&cargo_bin),
    )?;
    // Exit codes: 0 = Positive, 1 = Negative (receipt IS written),
    // 2 = worker error (no receipt). Always attempt the receipt read.
    let data = std::fs::read_to_string(receipt_path);
    let data = match data {
        Ok(d) => d,
        Err(e) => {
            if ok {
                return Err(io_err(out_s.clone(), e));
            }
            return Err(FactoryError::Dispatch(format!(
                "worker exited non-zero for {unit_id} with no readable receipt; tail:\n{tail}"
            )));
        }
    };
    if !ok {
        // Non-zero exit with a receipt: valence Negative path; the receipt
        // still carries test_pass=false and the evidence. Surface the tail.
        eprintln!("[dispatch] worker for {unit_id} exited non-zero; tail:\n{tail}");
    }
    let receipt: WorkerReceipt = serde_json::from_str(&data).map_err(|e| FactoryError::Json {
        path: out_s,
        source: e,
    })?;
    if receipt.unit_id != unit_id {
        return Err(FactoryError::Dispatch(format!(
            "receipt unit_id mismatch: want {unit_id}, got {}",
            receipt.unit_id
        )));
    }
    Ok(receipt)
}

// ---------------------------------------------------------------------------
// One unit, end to end. Infallible: errors become Failed outcomes.
// ---------------------------------------------------------------------------

fn dispatch_one(
    cfg: &DispatchConfig,
    unit: &WorkUnit,
    provider: &str,
    rules: &[String],
) -> UnitOutcome {
    let failed = |worktree: String, receipt_path: Option<String>, note: String| UnitOutcome {
        unit_id: unit.id.clone(),
        provider: provider.to_string(),
        status: UnitStatus::Failed,
        worktree,
        receipt_path,
        note,
    };
    let worktree = match create_worktree(cfg, &unit.id) {
        Ok(p) => p,
        Err(e) => {
            return failed(
                String::new(),
                None,
                format!("worktree creation failed: {e}"),
            )
        }
    };
    let worktree_s = worktree.display().to_string();

    let assignment_path = worktree.join("assignment.json");
    if let Err(e) = write_assignment(cfg, unit, provider, rules, &worktree, &assignment_path) {
        return failed(worktree_s, None, format!("assignment write failed: {e}"));
    }

    let receipt_path = match ensure_under(&cfg.workdir, &format!("receipts/units/{}.receipt.json", unit.id)) {
        Ok(p) => p,
        Err(e) => return failed(worktree_s, None, format!("receipt path failed: {e}")),
    };
    if let Some(parent) = receipt_path.parent() {
        if let Err(e) = std::fs::create_dir_all(parent) {
            return failed(
                worktree_s,
                None,
                format!("receipt dir failed: {}", io_err(parent.display().to_string(), e)),
            );
        }
    }

    let receipt = match run_worker(cfg, &assignment_path, &receipt_path, &unit.id) {
        Ok(r) => r,
        Err(e) => {
            return failed(
                worktree_s,
                Some(receipt_path.display().to_string()),
                format!("worker failed: {e}"),
            )
        }
    };

    // Validate every artifact path: confined to the workdir, and exists.
    // (Relative artifact paths are worktree-relative per the worker contract.)
    for art in &receipt.artifacts {
        match resolve_artifact(&cfg.workdir, &worktree, &art.path) {
            Ok(p) if p.exists() => {}
            Ok(_) => {
                return failed(
                    worktree_s,
                    Some(receipt_path.display().to_string()),
                    format!("artifact missing: {}", art.path),
                )
            }
            Err(e) => {
                return failed(
                    worktree_s,
                    Some(receipt_path.display().to_string()),
                    format!("artifact escapes workdir: {e}"),
                )
            }
        }
    }

    let status = if receipt.test_pass {
        UnitStatus::Done
    } else {
        UnitStatus::Failed
    };
    let note = format!(
        "provider={} valence={} test_pass={} artifacts={} elapsed={}s",
        receipt.provider,
        receipt.valence,
        receipt.test_pass,
        receipt.artifacts.len(),
        receipt.elapsed_secs
    );
    UnitOutcome {
        unit_id: unit.id.clone(),
        provider: provider.to_string(),
        status,
        worktree: worktree_s,
        receipt_path: Some(receipt_path.display().to_string()),
        note,
    }
}

/// Dispatch one round: up to `parallel` pending units (FIFO), each in its own
/// thread, each with its own worktree and hard timeout. Applies outcomes to
/// the state (persisted per transition). Returns the outcomes in FIFO order.
pub fn dispatch_round(
    cfg: &DispatchConfig,
    state: &mut FactoryState,
    units: &[WorkUnit],
    rules: &[String],
) -> Result<Vec<UnitOutcome>> {
    if cfg.parallel == 0 {
        return Err(FactoryError::Dispatch(
            "--parallel must be at least 1".into(),
        ));
    }
    let mut batch: Vec<(WorkUnit, String)> = Vec::new();
    for (i, id) in state.pending_ids(cfg.parallel).iter().enumerate() {
        if let Some(u) = units.iter().find(|u| &u.id == id) {
            batch.push((u.clone(), provider_for(i).to_string()));
        }
    }
    if batch.is_empty() {
        return Ok(Vec::new());
    }

    // Mark running first, in FIFO order, so the queue state is deterministic
    // even if a worker thread dies instantly.
    for (unit, _) in &batch {
        let wt = worktree_path_for(&cfg.workdir, &unit.id)?;
        state.transition(&unit.id, UnitStatus::Running)?;
        state.set_worktree(&unit.id, &wt.to_string_lossy())?;
    }

    let outcomes: Vec<(String, UnitOutcome)> = std::thread::scope(|s| {
        let handles: Vec<(String, std::thread::ScopedJoinHandle<'_, UnitOutcome>)> = batch
            .iter()
            .map(|(unit, provider)| {
                let id = unit.id.clone();
                let h = s.spawn(|| dispatch_one(cfg, unit, provider, rules));
                (id, h)
            })
            .collect();
        handles
            .into_iter()
            .map(|(id, h)| {
                let outcome = h.join().unwrap_or_else(|_| UnitOutcome {
                    unit_id: id.clone(),
                    provider: String::new(),
                    status: UnitStatus::Failed,
                    worktree: String::new(),
                    receipt_path: None,
                    note: "dispatcher thread panicked".into(),
                });
                (id, outcome)
            })
            .collect()
    });

    let mut applied = Vec::with_capacity(outcomes.len());
    for (id, outcome) in outcomes {
        debug_assert_eq!(id, outcome.unit_id);
        state.transition(&outcome.unit_id, outcome.status)?;
        if let Some(rp) = &outcome.receipt_path {
            state.set_receipt(&outcome.unit_id, rp)?;
        }
        applied.push(outcome);
    }
    Ok(applied)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::partition::Constraints;

    fn test_unit(id: &str, n: u32) -> WorkUnit {
        WorkUnit {
            id: id.to_string(),
            goal_n: n,
            goal_text: format!("Test goal {n}"),
            struct_name: format!("TestUnit{n}"),
            inputs: vec![organelle_core::TypeRef::global("Text")],
            outputs: vec![organelle_core::TypeRef::global("Text")],
            constraints: Constraints::default(),
            typed: false,
            deps: Vec::new(),
        }
    }

    fn test_state(dir: &Path, n_units: usize) -> FactoryState {
        let ids: Vec<String> = (1..=n_units).map(|i| format!("u{i}")).collect();
        FactoryState::open(&dir.join("state.json"), &ids).unwrap()
    }

    /// A fake worker binary (POSIX shell, no Python — the worker layer is
    /// 100% Rust): reads --assignment/--out, writes a minimal valid
    /// organelle source into the worktree, and a passing receipt.
    /// The `worktree` subcommand exits 1 (unimplemented in the fake), so
    /// `create_worktree` falls through to git/plain-dir creation.
    fn fake_worker_script(dir: &Path) -> PathBuf {
        let path = dir.join("fake_worker.sh");
        let script = r#"#!/bin/sh
if [ "$1" = "worktree" ]; then exit 1; fi
assign=""; out=""
while [ $# -gt 0 ]; do
  case "$1" in
    --assignment) assign="$2"; shift 2;;
    --out) out="$2"; shift 2;;
    *) shift;;
  esac
done
jget() { sed -n "s/^[[:space:]]*\"$1\": *\"\([^\"]*\)\".*/\1/p" "$2" | head -1; }
uid=$(jget unit_id "$assign")
struct=$(jget struct_name "$assign")
provider=$(jget provider "$assign")
wt=$(jget worktree "$assign")
src="use organelle_core::{Organelle, OrganelleError};
pub struct $struct;
impl Organelle for $struct {
    fn name(&self) -> &str { \"$uid\" }
    fn layer(&self) -> organelle_core::Layer { organelle_core::Layer::Global }
    fn mutation_class(&self) -> organelle_core::MutationClass { organelle_core::MutationClass::ReadOnly }
    fn inputs(&self) -> Vec<organelle_core::TypeRef> { vec![] }
    fn outputs(&self) -> Vec<organelle_core::TypeRef> { vec![] }
    fn execute(&self, _i: &[organelle_core::TypedValue]) -> Result<Vec<organelle_core::TypedValue>, OrganelleError> { Ok(vec![]) }
}
"
printf '%s' "$src" > "$wt/$uid.rs"
h=$(printf '%s' "$src" | sha256sum | cut -d' ' -f1)
printf '{"unit_id": "%s", "provider": "%s", "valence": "positive", "artifacts": [{"path": "%s/%s.rs", "sha256": "%s"}], "test_pass": true, "elapsed_secs": 1}' "$uid" "$provider" "$wt" "$uid" "$h" > "$out"
"#;
        std::fs::write(&path, script).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        path
    }

    #[test]
    fn assignment_carries_input_hash() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = DispatchConfig::new(dir.path().to_path_buf());
        cfg.input_hash = Some("deadbeef".into());
        let u = test_unit("u1", 1);
        let wt = dir.path().join("wt");
        std::fs::create_dir_all(&wt).unwrap();
        let dest = wt.join("assignment.json");
        write_assignment(&cfg, &u, "deepseek", &[], &wt, &dest).unwrap();
        let v: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&dest).unwrap()).unwrap();
        assert_eq!(v["input_hash"], serde_json::json!("deadbeef"));
        assert_eq!(v["unit_id"], serde_json::json!("u1"));
        assert_eq!(v["provider"], serde_json::json!("deepseek"));
    }

    #[test]
    fn resolve_artifact_worktree_relative() {
        let dir = tempfile::tempdir().unwrap();
        let wt = dir.path().join("worktrees/u1");
        std::fs::create_dir_all(wt.join("src")).unwrap();
        // Relative paths resolve against the worktree (real worker contract).
        let p = resolve_artifact(dir.path(), &wt, "src/u1.rs").unwrap();
        assert_eq!(p, wt.join("src/u1.rs"));
        // Escape attempts rejected (../../../ from worktrees/u1 leaves the workdir).
        assert!(resolve_artifact(dir.path(), &wt, "../../../etc/passwd").is_err());
        assert!(resolve_artifact(dir.path(), &wt, "/etc/passwd").is_err());
        // Absolute path under the workdir is fine.
        let abs = wt.join("src/u1.rs").to_string_lossy().into_owned();
        assert!(resolve_artifact(dir.path(), &wt, &abs).is_ok());
    }

    #[test]
    fn provider_rotation_is_round_robin() {
        assert_eq!(provider_for(0), "deepseek");
        assert_eq!(provider_for(1), "nvidia");
        assert_eq!(provider_for(2), "gemini");
        assert_eq!(provider_for(3), "deepseek");
    }

    #[test]
    fn ensure_under_refuses_escape() {
        let dir = tempfile::tempdir().unwrap();
        assert!(ensure_under(dir.path(), "worktrees/u1").is_ok());
        assert!(ensure_under(dir.path(), "../escape").is_err());
        assert!(ensure_under(dir.path(), "a/../../escape").is_err());
        assert!(matches!(
            resolve_under(dir.path(), "/etc/passwd"),
            Err(FactoryError::PathEscape(_))
        ));
    }

    #[test]
    fn skeleton_contains_struct_and_types() {
        let u = test_unit("u1", 1);
        let sk = trait_skeleton(&u);
        assert!(sk.contains("pub struct TestUnit1;"));
        assert!(sk.contains("impl Organelle for TestUnit1"));
        assert!(sk.contains("TypeRef::new(Layer::Global, \"Text\")"));
        assert!(sk.contains("test-unit1"));
    }

    #[test]
    fn typed_skeleton_is_typed_organelle() {
        let mut u = test_unit("u1", 1);
        u.typed = true;
        let sk = trait_skeleton(&u);
        assert!(sk.contains("impl TypedOrganelle for TestUnit1"));
        assert!(sk.contains("pub fn new() -> Self"));
        assert!(sk.contains("pub fn manifest_v1() -> OrganelleManifestV1"));
        assert!(sk.contains("pub const CODON"));
        assert!(sk.contains("emit_checked_in_manifest"));
        assert!(!sk.contains("impl Organelle for TestUnit1"));
    }

    #[test]
    fn assignment_carries_typed_and_deps() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = DispatchConfig::new(dir.path().to_path_buf());
        let mut u = test_unit("u1", 1);
        u.typed = true;
        u.deps = vec![crate::typed::DepSpec {
            name: "organelle-typed".into(),
            source: crate::typed::DepSource::Path(
                "/home/hatch/workspace/organelles/crates/organelle-typed".into(),
            ),
        }];
        let wt = dir.path().join("wt");
        std::fs::create_dir_all(&wt).unwrap();
        let dest = wt.join("assignment.json");
        write_assignment(&cfg, &u, "deepseek", &[], &wt, &dest).unwrap();
        let v: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&dest).unwrap()).unwrap();
        assert_eq!(v["typed"], serde_json::json!(true));
        assert_eq!(v["deps"][0]["name"], serde_json::json!("organelle-typed"));
        assert!(v["trait_skeleton"]
            .as_str()
            .unwrap()
            .contains("TypedOrganelle"));
    }

    #[test]
    fn dispatch_round_with_fake_worker() {
        let dir = tempfile::tempdir().unwrap();
        let worker = fake_worker_script(dir.path());
        let mut cfg = DispatchConfig::new(dir.path().to_path_buf());
        cfg.parallel = 2;
        cfg.unit_timeout_secs = 30;
        cfg.worker_script = Some(worker);

        let units = vec![test_unit("u1", 1), test_unit("u2", 2), test_unit("u3", 3)];
        let mut state = test_state(dir.path(), 3);

        let outcomes = dispatch_round(&cfg, &mut state, &units, &[]).unwrap();
        assert_eq!(outcomes.len(), 2); // parallel=2
        // FIFO: u1 then u2, providers round-robin.
        assert_eq!(outcomes[0].unit_id, "u1");
        assert_eq!(outcomes[0].provider, "deepseek");
        assert_eq!(outcomes[1].unit_id, "u2");
        assert_eq!(outcomes[1].provider, "nvidia");
        for o in &outcomes {
            assert_eq!(o.status, UnitStatus::Done, "note: {}", o.note);
            assert!(o.receipt_path.is_some());
        }
        // State persisted.
        assert_eq!(state.get("u1").unwrap().status, UnitStatus::Done);
        assert_eq!(state.get("u3").unwrap().status, UnitStatus::Pending);

        // Second round picks up u3.
        let outcomes2 = dispatch_round(&cfg, &mut state, &units, &[]).unwrap();
        assert_eq!(outcomes2.len(), 1);
        assert_eq!(outcomes2[0].unit_id, "u3");
        assert_eq!(outcomes2[0].provider, "deepseek"); // rotation restarts per round
    }

    #[test]
    fn dispatch_round_recovers_orphaned_running_after_crash() {
        // Bug-hunt wave 2, end to end: a scheduler that died after
        // marking u1 Running (persisted) but before applying the
        // outcome leaves u1 un-dispatchable forever — pending_ids
        // only returns Pending, so a restarted scheduler exits with
        // "units still pending" on every relaunch. The restart
        // (fresh open) must re-queue the orphan and dispatch it.
        let dir = tempfile::tempdir().unwrap();
        let worker = fake_worker_script(dir.path());
        let mut cfg = DispatchConfig::new(dir.path().to_path_buf());
        cfg.worker_script = Some(worker);
        cfg.unit_timeout_secs = 30;

        let units = vec![test_unit("u1", 1)];
        // The dead scheduler's on-disk state.
        {
            let mut state = test_state(dir.path(), 1);
            state.transition("u1", UnitStatus::Running).unwrap();
        }
        // Restart: open() is the resume path.
        let mut state = test_state(dir.path(), 1);
        assert_eq!(state.get("u1").unwrap().status, UnitStatus::Pending);
        let outcomes = dispatch_round(&cfg, &mut state, &units, &[]).unwrap();
        assert_eq!(outcomes.len(), 1);
        assert_eq!(
            outcomes[0].status,
            UnitStatus::Done,
            "note: {}",
            outcomes[0].note
        );
        assert_eq!(state.get("u1").unwrap().status, UnitStatus::Done);
    }

    #[test]
    fn dispatch_marks_failed_on_bad_receipt() {
        let dir = tempfile::tempdir().unwrap();
        // Worker that writes garbage receipt.
        let bad = dir.path().join("bad_worker.sh");
        std::fs::write(
            &bad,
            "#!/bin/sh\nif [ \"$1\" = \"worktree\" ]; then exit 1; fi\nout=\"\"\nwhile [ $# -gt 0 ]; do case \"$1\" in --out) out=\"$2\"; shift 2;; *) shift;; esac; done\nprintf 'not json' > \"$out\"\n",
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&bad, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let mut cfg = DispatchConfig::new(dir.path().to_path_buf());
        cfg.worker_script = Some(bad);
        cfg.unit_timeout_secs = 30;

        let units = vec![test_unit("u1", 1)];
        let mut state = test_state(dir.path(), 1);
        let outcomes = dispatch_round(&cfg, &mut state, &units, &[]).unwrap();
        assert_eq!(outcomes.len(), 1);
        assert_eq!(outcomes[0].status, UnitStatus::Failed);
        assert_eq!(state.get("u1").unwrap().status, UnitStatus::Failed);
    }

    #[test]
    fn dispatch_fails_cleanly_without_worker_layer() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = DispatchConfig::new(dir.path().to_path_buf()); // no worker_script, none on disk
        let units = vec![test_unit("u1", 1)];
        let mut state = test_state(dir.path(), 1);
        let outcomes = dispatch_round(&cfg, &mut state, &units, &[]).unwrap();
        assert_eq!(outcomes[0].status, UnitStatus::Failed);
        assert!(outcomes[0].note.contains("worker layer"));
    }

    #[test]
    fn worker_timeout_kills_subprocess() {
        let dir = tempfile::tempdir().unwrap();
        let slow = dir.path().join("slow.sh");
        std::fs::write(&slow, "#!/bin/sh\nsleep 30\n").unwrap();
        let slow_s = slow.to_string_lossy().into_owned();
        let err = run_cmd_timeout(&["sh", &slow_s], dir.path(), 1, None).unwrap_err();
        assert!(matches!(err, FactoryError::Timeout(1, _)));
    }

    #[test]
    fn create_worktree_is_idempotent() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = DispatchConfig::new(dir.path().to_path_buf());
        let a = create_worktree(&cfg, "u1").unwrap();
        let b = create_worktree(&cfg, "u1").unwrap();
        assert_eq!(a, b);
        assert!(a.starts_with(dir.path().canonicalize().unwrap()));
    }
}
