//! Assembler: collected unit sources → one `Composed` organelle.
//!
//! When every unit is done, the assembler:
//! 1. copies each unit's `<id>.rs` (from its receipt artifacts) into
//!    `<workdir>/assembly/src/<id>.rs`;
//! 2. generates `assembly/src/lib.rs` with `pub mod` declarations and a
//!    `build() -> organelle_core::Composed` that wires the units in
//!    goal-number order (sequential 0→1→2…, or the work order's `WIRING:`
//!    section when present — only type-compatible edges are emitted);
//! 3. runs `cargo test` inside `assembly/` with a hard timeout;
//! 4. emits `assembly/receipt.json` with `{units, test_pass, plan_hash}`.
//!
//! `plan_hash` is sha256 over the concatenated artifact hashes in goal order:
//! same units → same hash. Determinism proof for the assembly step.

use crate::dispatch::{resolve_under, run_cmd_timeout_full, tail_lines, WorkerReceipt};
use crate::parser::WorkOrder;
use crate::partition::WorkUnit;
use crate::state::FactoryState;
use crate::{io_err, FactoryError, Result};
use organelle_core::Layer;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::Instant;

/// Default hard timeout for `cargo test` in the assembly (10 minutes).
pub const DEFAULT_ASSEMBLY_TEST_TIMEOUT_SECS: u64 = 600;

#[derive(Debug, Clone)]
pub struct AssembleConfig {
    pub workdir: PathBuf,
    pub cargo_test_timeout_secs: u64,
    /// Provenance: sha256 hex of the raw work-order bytes (from --input-hash).
    pub input_hash: Option<String>,
}

impl AssembleConfig {
    pub fn new(workdir: PathBuf) -> Self {
        Self {
            workdir,
            cargo_test_timeout_secs: DEFAULT_ASSEMBLY_TEST_TIMEOUT_SECS,
            input_hash: None,
        }
    }
}

/// sha256 of one unit's receipt file bytes — provenance per unit.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct UnitHash {
    pub unit_id: String,
    pub receipt_hash: String,
}

/// Receipt for the assembly step. Also written to
/// `<workdir>/receipts/composition.json` for the API server.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AssemblyReceipt {
    pub units: Vec<String>,
    pub test_pass: bool,
    pub plan_hash: String,
    pub test_output_tail: String,
    pub elapsed_secs: u64,
    /// Provenance: sha256 hex of the raw work-order bytes (from --input-hash).
    pub input_hash: Option<String>,
    /// Per-unit provenance: sha256 of each unit's receipt file bytes.
    pub unit_hashes: Vec<UnitHash>,
}

/// Flat test summary for the API server: `<workdir>/test_results.json`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TestSummary {
    pub passed: u64,
    pub failed: u64,
}

/// Parse `cargo test` output: sum `passed`/`failed` across every
/// `test result:` summary line (one per test target).
/// Lines look like: `test result: ok. 2 passed; 0 failed; 0 ignored; …`
pub fn parse_test_counts(output: &str) -> (u64, u64) {
    let mut passed = 0u64;
    let mut failed = 0u64;
    for line in output.lines() {
        let rest = match line.trim().strip_prefix("test result:") {
            Some(r) => r,
            None => continue,
        };
        let toks: Vec<&str> = rest.split_whitespace().collect();
        for (i, t) in toks.iter().enumerate() {
            let word = t.trim_end_matches([';', ',']);
            if word != "passed" && word != "failed" {
                continue;
            }
            let prev = toks.get(i.saturating_sub(1)).copied().unwrap_or("");
            let n: u64 = prev
                .trim_end_matches([';', ','])
                .parse()
                .unwrap_or(0);
            if word == "passed" {
                passed += n;
            } else {
                failed += n;
            }
        }
    }
    (passed, failed)
}

/// Assemble all done units into `<workdir>/assembly` and test it.
pub fn assemble(
    cfg: &AssembleConfig,
    order: &WorkOrder,
    units: &[WorkUnit],
    state: &FactoryState,
) -> Result<AssemblyReceipt> {
    let started = Instant::now();
    if !state.all_done() {
        return Err(FactoryError::Assembly(
            "cannot assemble: not all units are done".into(),
        ));
    }

    let assembly_dir = crate::dispatch::ensure_under(&cfg.workdir, "assembly")?;
    let src_dir = assembly_dir.join("src");
    std::fs::create_dir_all(&src_dir).map_err(|e| io_err(src_dir.display().to_string(), e))?;

    // Units in goal order.
    let mut ordered: Vec<&WorkUnit> = units.iter().collect();
    ordered.sort_by_key(|u| u.goal_n);

    // 1. Copy each unit's <id>.rs into assembly/src/<id>.rs,
    //    and hash each unit's receipt file bytes for provenance.
    //    Resolve the composed struct per unit from its source: the type
    //    that implements Organelle (see resolve_composed_struct).
    let mut artifact_hashes: Vec<String> = Vec::new();
    let mut unit_hashes: Vec<UnitHash> = Vec::new();
    let mut effective_units: Vec<WorkUnit> = Vec::new();
    for unit in &ordered {
        let receipt_bytes = read_unit_receipt_bytes(&cfg.workdir, state, unit)?;
        let src = find_unit_source(&cfg.workdir, state, unit)?;
        let dest = src_dir.join(format!("{}.rs", unit.id));
        let bytes = std::fs::read(&src).map_err(|e| io_err(src.display().to_string(), e))?;
        let mut h = Sha256::new();
        h.update(&bytes);
        artifact_hashes.push(format!("{:x}", h.finalize()));
        let mut rh = Sha256::new();
        rh.update(&receipt_bytes);
        unit_hashes.push(UnitHash {
            unit_id: unit.id.clone(),
            receipt_hash: format!("{:x}", rh.finalize()),
        });
        std::fs::write(&dest, &bytes).map_err(|e| io_err(dest.display().to_string(), e))?;
        let mut eff = (*unit).clone();
        eff.struct_name =
            resolve_composed_struct(&String::from_utf8_lossy(&bytes), &unit.struct_name);
        effective_units.push(eff);
    }

    // 2. Generate assembly/Cargo.toml + src/lib.rs.
    write_assembly_manifest(&assembly_dir)?;
    let eff_refs: Vec<&WorkUnit> = effective_units.iter().collect();
    let lib_rs = generate_lib_rs(order, &eff_refs);
    std::fs::write(src_dir.join("lib.rs"), lib_rs)
        .map_err(|e| io_err(src_dir.join("lib.rs").display().to_string(), e))?;

    // 3. cargo test with hard timeout (full output; we parse test counts).
    let cargo_bin = std::env::var("HOME")
        .map(|h| format!("{h}/.cargo/bin"))
        .unwrap_or_default();
    let (test_pass, full_output) = match run_cmd_timeout_full(
        &["cargo", "test"],
        &assembly_dir,
        cfg.cargo_test_timeout_secs,
        Some(&cargo_bin),
    ) {
        Ok((ok, out)) => (ok, out),
        Err(FactoryError::Timeout(secs, what)) => {
            return Err(FactoryError::Timeout(secs, format!("assembly cargo test: {what}")))
        }
        Err(e) => return Err(e),
    };
    let (passed, failed) = parse_test_counts(&full_output);
    let tail = tail_lines(&full_output, 40);

    // 4. Receipt.
    let mut hasher = Sha256::new();
    for h in &artifact_hashes {
        hasher.update(h.as_bytes());
    }
    let receipt = AssemblyReceipt {
        units: ordered.iter().map(|u| u.id.clone()).collect(),
        test_pass,
        plan_hash: format!("{:x}", hasher.finalize()),
        test_output_tail: tail,
        elapsed_secs: started.elapsed().as_secs(),
        input_hash: cfg.input_hash.clone(),
        unit_hashes,
    };
    let receipt_data =
        serde_json::to_string_pretty(&receipt).map_err(|e| FactoryError::Json {
            path: "assembly receipt".to_string(),
            source: e,
        })?;
    // assembly/receipt.json (local record) …
    let receipt_path = assembly_dir.join("receipt.json");
    std::fs::write(&receipt_path, &receipt_data)
        .map_err(|e| io_err(receipt_path.display().to_string(), e))?;
    // … and <workdir>/receipts/composition.json (API server layout).
    let comp_path = crate::dispatch::ensure_under(&cfg.workdir, "receipts/composition.json")?;
    if let Some(parent) = comp_path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| io_err(parent.display().to_string(), e))?;
    }
    std::fs::write(&comp_path, &receipt_data)
        .map_err(|e| io_err(comp_path.display().to_string(), e))?;

    // <workdir>/test_results.json — flat summary for the API server.
    let summary = TestSummary { passed, failed };
    let summary_path = crate::dispatch::ensure_under(&cfg.workdir, "test_results.json")?;
    let summary_data =
        serde_json::to_string_pretty(&summary).map_err(|e| FactoryError::Json {
            path: summary_path.display().to_string(),
            source: e,
        })?;
    std::fs::write(&summary_path, summary_data)
        .map_err(|e| io_err(summary_path.display().to_string(), e))?;

    Ok(receipt)
}

/// Read a unit's receipt file bytes (path recorded in the queue state).
fn read_unit_receipt_bytes(
    workdir: &Path,
    state: &FactoryState,
    unit: &WorkUnit,
) -> Result<Vec<u8>> {
    let rp = state
        .get(&unit.id)
        .and_then(|u| u.receipt_path.as_deref())
        .ok_or_else(|| FactoryError::Assembly(format!("no receipt recorded for unit {}", unit.id)))?;
    let resolved = resolve_under(workdir, rp)?;
    std::fs::read(&resolved).map_err(|e| io_err(resolved.display().to_string(), e))
}

/// Locate the unit's `<id>.rs`: first artifact in the receipt whose path ends
/// with `<id>.rs` (relative artifact paths are worktree-relative per the
/// worker contract), else `<worktree>/<id>.rs`, else `<worktree>/src/<id>.rs`
/// (where the real worker writes generated code).
fn find_unit_source(
    workdir: &Path,
    state: &FactoryState,
    unit: &WorkUnit,
) -> Result<PathBuf> {
    let want_suffix = format!("{}.rs", unit.id);
    let wt_path: Option<PathBuf> = state
        .get(&unit.id)
        .and_then(|u| u.worktree.as_deref())
        .map(|w| {
            let p = Path::new(w);
            if p.is_absolute() {
                // Scheduler-created worktree path from our own state file.
                // Worktrees live outside the job workdir by design (factory
                // sandbox), so don't force them under workdir.
                Ok(p.to_path_buf())
            } else {
                resolve_under(workdir, w)
            }
        })
        .transpose()?;
    if let Some(rp) = state
        .get(&unit.id)
        .and_then(|u| u.receipt_path.as_deref())
    {
        let rp_resolved = resolve_under(workdir, rp)?;
        if let Ok(data) = std::fs::read_to_string(&rp_resolved) {
            if let Ok(receipt) = serde_json::from_str::<WorkerReceipt>(&data) {
                for art in &receipt.artifacts {
                    if art.path.ends_with(&want_suffix) {
                        let p = match &wt_path {
                            Some(w) => crate::dispatch::resolve_artifact(workdir, w, &art.path)?,
                            None => resolve_under(workdir, &art.path)?,
                        };
                        if p.exists() {
                            return Ok(p);
                        }
                    }
                }
            }
        }
    }
    // Fallbacks: <worktree>/<id>.rs, then <worktree>/src/<id>.rs.
    if let Some(w) = &wt_path {
        for cand in [
            w.join(format!("{}.rs", unit.id)),
            w.join("src").join(format!("{}.rs", unit.id)),
        ] {
            if cand.exists() {
                return Ok(cand);
            }
        }
    }
    Err(FactoryError::Assembly(format!(
        "no {}.rs artifact found for unit {}",
        unit.id, unit.id
    )))
}

fn write_assembly_manifest(assembly_dir: &Path) -> Result<()> {
    // organelle-core lives at <organelle>/core relative to this crate's tree;
    // locate it from the current executable's crate manifest is overkill —
    // instead resolve via the scheduler crate's own Cargo.toml location is
    // also fragile. Deterministic approach: the core dir is a sibling of the
    // factory dir two levels up from the scheduler; but workdir is arbitrary.
    // So: probe upward from the scheduler's compile-time manifest dir.
    let core_dir = core_dir_from_manifest();
    let manifest = format!(
        r#"[package]
name = "assembly"
version = "0.1.0"
edition = "2021"

# Generated by organelle-factory. Do not hand-edit.

[dependencies]
organelle-core = {{ path = "{}" }}
organelle-contracts = {{ path = "/home/hatch/workspace/ingest-etl/organelle-contracts" }}
serde = {{ version = "1.0", features = ["derive"] }}
serde_json = "1.0"
thiserror = "2.0"
sha2 = "0.10"
hex = "0.4"
rusqlite = {{ version = "0.38", features = ["bundled", "backup"] }}
"#,
        core_dir.display()
    );
    let path = assembly_dir.join("Cargo.toml");
    std::fs::write(&path, manifest).map_err(|e| io_err(path.display().to_string(), e))?;
    // Fresh assembly: remove any stale Cargo.lock so the resolve is clean.
    let lock = assembly_dir.join("Cargo.lock");
    if lock.exists() {
        std::fs::remove_file(&lock).map_err(|e| io_err(lock.display().to_string(), e))?;
    }
    Ok(())
}

/// Locate `<organelle>/core` relative to this crate's compile-time manifest
/// dir (`factory/scheduler` → `../../core`). Falls back to a `core` dir next
/// to the workdir's factory layout if the layout moved.
fn core_dir_from_manifest() -> PathBuf {
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let cand = manifest_dir.join("../../core");
    if cand.join("Cargo.toml").exists() {
        return cand;
    }
    // Fallback: sibling of the scheduler dir name-wise (kept for portability).
    manifest_dir.join("../../core")
}

/// The type the assembler composes for a unit: the type that actually
/// implements `Organelle` in the unit source, falling back to the
/// work order's declared struct name when no impl is found.
///
/// The declared struct is the unit's WORKING type, which may carry fields
/// (fb-durable FB6-U1: `CfProxyProvider` holds model/scratch/binary and
/// cannot be built with `Box::new(Type)`). The unit may additionally
/// define a fieldless marker that implements `Organelle`
/// (`CfProxyProviderOrganelle`); the assembler must compose THAT type —
/// the old code composed the declared name unconditionally and generated
/// uncompilable `Box::new(u1::CfProxyProvider)` (E0423), failing the whole
/// assembly after all 5 units had passed (2026-11-19).
pub fn resolve_composed_struct(source: &str, declared: &str) -> String {
    for line in source.lines() {
        let t = line.trim();
        let Some(rest) = t.strip_prefix("impl ") else {
            continue;
        };
        let rest = rest.strip_prefix("organelle_core::").unwrap_or(rest);
        let Some(after) = rest.strip_prefix("Organelle for ") else {
            continue;
        };
        let name: String = after
            .chars()
            .take_while(|c| c.is_alphanumeric() || *c == '_')
            .collect();
        if !name.is_empty() {
            return name;
        }
    }
    declared.to_string()
}

/// Generate `assembly/src/lib.rs`: `pub mod` per unit + `build()`.
/// The struct composed per unit is the one `assemble()` resolved via
/// `resolve_composed_struct` (the type implementing `Organelle`), NOT
/// necessarily the work order's declared struct name — see above.
pub fn generate_lib_rs(order: &WorkOrder, units: &[&WorkUnit]) -> String {
    let mut out = String::new();
    out.push_str("//! Assembled organelle application — generated by organelle-factory.\n");
    out.push_str("//! Do not hand-edit; regenerate via the scheduler.\n\n");
    for u in units {
        out.push_str(&format!("pub mod {};\n", u.id));
    }
    out.push('\n');

    // member index per goal number
    let idx_of: HashMap<u32, usize> = units
        .iter()
        .enumerate()
        .map(|(i, u)| (u.goal_n, i))
        .collect();

    let layer = units
        .first()
        .and_then(|u| u.inputs.first().map(|t| t.layer))
        .unwrap_or(Layer::Global);

    out.push_str("/// Build the composed organelle: all units wired in goal order.\n");
    out.push_str("pub fn build() -> organelle_core::Composed {\n");
    out.push_str(&format!(
        "    let mut composed = organelle_core::Composed::new(\"assembly\", organelle_core::Layer::{:?});\n",
        layer
    ));
    for u in units {
        out.push_str(&format!(
            "    composed.add(Box::new({}::{}));\n",
            u.id, u.struct_name
        ));
    }

    // Wiring edges: explicit WIRING: section, else sequential 0→1→2….
    // Emit only type-compatible edges; the rest get a comment explaining why.
    let mut edges: Vec<(u32, usize, u32, usize)> = Vec::new();
    if order.wiring.is_empty() {
        for w in units.windows(2) {
            edges.push((w[0].goal_n, 0, w[1].goal_n, 0));
        }
    } else {
        for spec in &order.wiring {
            edges.push((spec.from_goal, spec.from_out, spec.to_goal, spec.to_in));
        }
    }
    for (fg, fo, tg, ti) in edges {
        match (idx_of.get(&fg), idx_of.get(&tg)) {
            (Some(&fi), Some(&ti_idx)) => {
                let from_u = units[fi];
                let to_u = units[ti_idx];
                let out_ty = from_u.outputs.get(fo);
                let in_ty = to_u.inputs.get(ti);
                match (out_ty, in_ty) {
                    (Some(o), Some(i)) if o == i => {
                        out.push_str(&format!(
                            "    composed.wire({fi}, {fo}, {ti_idx}, {ti}).expect(\"assembly wiring {fg}.{fo} -> {tg}.{ti} failed\");\n"
                        ));
                    }
                    _ => {
                        out.push_str(&format!(
                            "    // skipped wire {fg}.{fo} -> {tg}.{ti}: type-incompatible or undeclared ({:?} -> {:?})\n",
                            out_ty.map(|t| t.to_string()),
                            in_ty.map(|t| t.to_string())
                        ));
                    }
                }
            }
            _ => {
                out.push_str(&format!(
                    "    // skipped wire {fg}.{fo} -> {tg}.{ti}: unknown goal\n"
                ));
            }
        }
    }

    out.push_str("    composed\n}\n");
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parser::parse;
    use crate::state::UnitStatus;
    use organelle_core::TypeRef;

    fn unit(id: &str, n: u32, struct_name: &str) -> WorkUnit {
        WorkUnit {
            id: id.to_string(),
            goal_n: n,
            goal_text: format!("goal {n}"),
            struct_name: struct_name.to_string(),
            inputs: vec![TypeRef::global("Text")],
            outputs: vec![TypeRef::global("Text")],
            constraints: Default::default(),
        }
    }

    const UNIT_SRC: &str = r#"
use organelle_core::{Layer, MutationClass, Organelle, OrganelleError, TypeRef, TypedValue};

pub struct Echo;

impl Organelle for Echo {
    fn name(&self) -> &str { "echo" }
    fn layer(&self) -> Layer { Layer::Global }
    fn mutation_class(&self) -> MutationClass { MutationClass::ReadOnly }
    fn inputs(&self) -> Vec<TypeRef> { vec![TypeRef::global("Text")] }
    fn outputs(&self) -> Vec<TypeRef> { vec![TypeRef::global("Text")] }
    fn execute(&self, inputs: &[TypedValue]) -> Result<Vec<TypedValue>, OrganelleError> {
        Ok(vec![inputs[0].clone()])
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn echo_roundtrip() {
        let e = Echo;
        let v = TypedValue::new(TypeRef::global("Text"), serde_json::json!("hi"));
        let (o, val) = e.run(&[v]);
        assert_eq!(val, organelle_core::Valence::Positive);
        assert_eq!(o[0].data, serde_json::json!("hi"));
    }
}
"#;

    #[test]
    fn lib_rs_wires_sequentially_when_types_match() {
        let order = parse("T\n1. A\n2. B").unwrap();
        let (u1, u2) = (unit("u1", 1, "Echo"), unit("u2", 2, "Echo"));
        let src = generate_lib_rs(&order, &[&u1, &u2]);
        assert!(src.contains("pub mod u1;"));
        assert!(src.contains("pub mod u2;"));
        assert!(src.contains("composed.add(Box::new(u1::Echo));"));
        assert!(src.contains("composed.wire(0, 0, 1, 0)"));
        assert!(src.contains("pub fn build() -> organelle_core::Composed"));
    }

    #[test]
    fn lib_rs_skips_incompatible_wires_with_comment() {
        let order = parse("T\nWIRING:\n1.0 -> 2.0\n1. A\n2. B").unwrap();
        let mut u2 = unit("u2", 2, "Echo");
        u2.inputs = vec![TypeRef::global("Number")]; // mismatch vs u1's Text output
        let u1 = unit("u1", 1, "Echo");
        let src = generate_lib_rs(&order, &[&u1, &u2]);
        assert!(!src.contains("composed.wire("));
        assert!(src.contains("skipped wire 1.0 -> 2.0"));
    }

    #[test]
    fn resolve_composed_struct_prefers_organelle_impl() {
        // FB6-U1: declared CfProxyProvider has fields; the marker
        // CfProxyProviderOrganelle implements Organelle.
        let src = "pub struct CfProxyProvider { pub model: u8 }\nimpl Organelle for CfProxyProviderOrganelle {\n}\n";
        assert_eq!(
            resolve_composed_struct(src, "CfProxyProvider"),
            "CfProxyProviderOrganelle"
        );
        // Qualified path.
        let src = "impl organelle_core::Organelle for Marker {\n}\n";
        assert_eq!(resolve_composed_struct(src, "Working"), "Marker");
        // Impl type == declared: unchanged.
        let src = "pub struct Echo;\nimpl Organelle for Echo {\n}\n";
        assert_eq!(resolve_composed_struct(src, "Echo"), "Echo");
        // No Organelle impl: declared name stands.
        let src = "pub struct Working { pub x: u8 }\n";
        assert_eq!(resolve_composed_struct(src, "Working"), "Working");
    }

    #[test]
    fn lib_rs_honors_wiring_section() {
        let order = parse("T\nTYPES:\n1: in=%global:Text; out=%global:Text\n2: in=%global:Text; out=%global:Text\nWIRING:\n1.0 -> 2.0\n1. A\n2. B").unwrap();
        let (u1, u2) = (unit("u1", 1, "Echo"), unit("u2", 2, "Echo"));
        let src = generate_lib_rs(&order, &[&u1, &u2]);
        assert!(src.contains("composed.wire(0, 0, 1, 0)"));
    }

    /// Full assembler run: fake receipts + real unit sources → cargo test passes.
    #[test]
    fn assemble_runs_cargo_test() {
        let dir = tempfile::tempdir().unwrap();
        let workdir = dir.path();
        let order = parse("T\n1. Echo text\n2. Echo again").unwrap();
        let units = vec![unit("u1", 1, "Echo"), unit("u2", 2, "Echo")];

        // Fake receipts pointing at real sources (API-server layout).
        std::fs::create_dir_all(workdir.join("receipts/units")).unwrap();
        std::fs::create_dir_all(workdir.join("worktrees/u1")).unwrap();
        std::fs::create_dir_all(workdir.join("worktrees/u2")).unwrap();
        for (u, wt) in [("u1", "worktrees/u1"), ("u2", "worktrees/u2")] {
            let src_path = workdir.join(wt).join(format!("{u}.rs"));
            // Both fixture units implement `Echo`; module paths (u1::Echo,
            // u2::Echo) keep them distinct in the assembly.
            std::fs::write(&src_path, UNIT_SRC).unwrap();
            let receipt = WorkerReceipt {
                unit_id: u.to_string(),
                provider: "test".into(),
                valence: "positive".into(),
                artifacts: vec![crate::dispatch::Artifact {
                    path: src_path.to_string_lossy().into_owned(),
                    sha256: "x".into(),
                }],
                test_pass: true,
                elapsed_secs: 0.0,
            };
            std::fs::write(
                workdir.join(format!("receipts/units/{u}.receipt.json")),
                serde_json::to_string(&receipt).unwrap(),
            )
            .unwrap();
        }

        let mut state =
            FactoryState::open(&workdir.join("state.json"), &["u1".into(), "u2".into()]).unwrap();
        for u in ["u1", "u2"] {
            state.transition(u, UnitStatus::Done).unwrap();
            state
                .set_receipt(
                    u,
                    &workdir
                        .join(format!("receipts/units/{u}.receipt.json"))
                        .to_string_lossy(),
                )
                .unwrap();
        }

        let mut cfg = AssembleConfig::new(workdir.to_path_buf());
        cfg.input_hash = Some("abc123".to_string());
        let receipt = assemble(&cfg, &order, &units, &state).unwrap();
        assert!(receipt.test_pass, "tail:\n{}", receipt.test_output_tail);
        assert_eq!(receipt.units, vec!["u1".to_string(), "u2".to_string()]);
        assert_eq!(receipt.plan_hash.len(), 64);
        assert_eq!(receipt.input_hash.as_deref(), Some("abc123"));
        assert_eq!(receipt.unit_hashes.len(), 2);
        assert_eq!(receipt.unit_hashes[0].unit_id, "u1");
        assert_eq!(receipt.unit_hashes[0].receipt_hash.len(), 64);
        // Deterministic: same bytes → same plan hash.
        let receipt2 = assemble(&cfg, &order, &units, &state).unwrap();
        assert_eq!(receipt.plan_hash, receipt2.plan_hash);
        assert!(workdir.join("assembly/src/lib.rs").exists());
        assert!(workdir.join("assembly/receipt.json").exists());
        // API-server layout.
        assert!(workdir.join("receipts/composition.json").exists());
        let comp: AssemblyReceipt = serde_json::from_str(
            &std::fs::read_to_string(workdir.join("receipts/composition.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(comp.plan_hash, receipt.plan_hash);
        assert_eq!(comp.unit_hashes, receipt.unit_hashes);
        let summary: TestSummary = serde_json::from_str(
            &std::fs::read_to_string(workdir.join("test_results.json")).unwrap(),
        )
        .unwrap();
        assert!(summary.passed >= 2, "passed={}", summary.passed);
        assert_eq!(summary.failed, 0);
    }

    #[test]
    fn parse_test_counts_sums_targets() {
        let out = "running 2 tests\ntest a ... ok\ntest b ... ok\n\ntest result: ok. 2 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s\n\nrunning 1 test\ntest c ... FAILED\n\ntest result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.02s\n";
        assert_eq!(parse_test_counts(out), (2, 1));
        assert_eq!(parse_test_counts("no summary here"), (0, 0));
    }
}
