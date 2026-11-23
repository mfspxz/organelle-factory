//! Assembler: collected unit sources → one `Composed` organelle, or a
//! typed dispatcher (OQ-1 fix), or both.
//!
//! When every unit is done, the assembler:
//! 1. copies each unit's `<id>.rs` (from its receipt artifacts) into
//!    `<workdir>/assembly/src/<id>.rs`; typed units get the typedness
//!    check here too (fail-closed gate — a stub claiming typed is
//!    refused even if its worker receipt says it passed);
//! 2. carries each typed unit's `manifests/*.v1.json` into
//!    `<workdir>/assembly/manifests/` and validates them against the
//!    GO-50 locks (deterministic, before any test runs);
//! 3. generates `assembly/src/lib.rs` with `pub mod` declarations and
//!    a `build() -> organelle_core::Composed` for the plain units
//!    (wired in goal-number order, or the work order's `WIRING:`
//!    section when present — only type-compatible edges are emitted)
//!    and/or a `build_typed() -> organelle_typed::TypedDispatcher`
//!    for the typed units (each registered via `<Struct>::new()`);
//! 4. runs `cargo test` inside `assembly/` with a hard timeout;
//! 5. emits `assembly/receipt.json` with `{units, test_pass, plan_hash}`.
//!
//! `plan_hash` is sha256 over the concatenated artifact hashes in goal order
//! (unit sources, then carried manifest files in sorted order):
//! same units → same hash. Determinism proof for the assembly step.

use crate::dispatch::{resolve_under, run_cmd_timeout_full, tail_lines, WorkerReceipt};
use crate::parser::WorkOrder;
use crate::partition::WorkUnit;
use crate::state::FactoryState;
use crate::typed::{
    check_typedness, extract_codon, find_manifest_files, render_deps,
};
use crate::{io_err, FactoryError, Result};
use organelle_core::Layer;
use organelle_typed::{validate_manifest_v1_json, LockRegistry};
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

/// sha256 of one unit's receipt canonical payload (LCJ-1) — provenance per unit.
/// M1 (D5 fix): the old value hashed raw file bytes and changed on
/// re-serialization; the new value is stable across whitespace. Old and
/// new values are NOT comparable.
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
    /// Units composed via the typed path (OQ-1 fix). Empty for
    /// all-Composed orders.
    #[serde(default)]
    pub typed_units: Vec<String>,
    /// Typed manifest files carried through into `assembly/manifests/`
    /// (OQ-1 fix), as `unit-id/file.v1.json`. Empty when no typed unit
    /// produced a manifest file.
    #[serde(default)]
    pub manifest_files: Vec<String>,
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
    let mut typed_units: Vec<String> = Vec::new();
    let mut manifest_files: Vec<String> = Vec::new();
    let mut typed_codons: HashMap<String, Option<String>> = HashMap::new();
    for unit in &ordered {
        let receipt_bytes = read_unit_receipt_bytes(&cfg.workdir, state, unit)?;
        let src = find_unit_source(&cfg.workdir, state, unit)?;
        let dest = src_dir.join(format!("{}.rs", unit.id));
        let bytes = std::fs::read(&src).map_err(|e| io_err(src.display().to_string(), e))?;
        let source_text = String::from_utf8_lossy(&bytes);
        // 1a. Typedness gate (OQ-1 fix): a typed unit's source must
        // reference organelle_typed and implement TypedOrganelle.
        // This is the assembly-side fail-closed check — a stub whose
        // worker receipt claims a pass is refused here, before any
        // test runs.
        if unit.typed {
            check_typedness(&source_text).map_err(|msg| {
                FactoryError::Typedness(format!("unit {}: {msg}", unit.id))
            })?;
            typed_units.push(unit.id.clone());
            typed_codons.insert(unit.id.clone(), extract_codon(&source_text));
        }
        let mut h = Sha256::new();
        h.update(&bytes);
        artifact_hashes.push(format!("{:x}", h.finalize()));
        let receipt_hash = crate::receipt_hash::canonical_receipt_hash(&receipt_bytes)
            .map_err(|m| FactoryError::Assembly(format!("unit {}: {}", unit.id, m)))?;
        unit_hashes.push(UnitHash {
            unit_id: unit.id.clone(),
            receipt_hash,
        });
        std::fs::write(&dest, &bytes).map_err(|e| io_err(dest.display().to_string(), e))?;
        let mut eff = (*unit).clone();
        if !unit.typed {
            // Typed units compose via Struct::new() on the declared
            // name; only Composed units resolve the Organelle impl.
            eff.struct_name = resolve_composed_struct(&source_text, &unit.struct_name);
        }
        effective_units.push(eff);
    }

    // 1b. Carry typed manifests through (OQ-1 fix): each typed unit's
    // manifests/*.v1.json → assembly/manifests/, validated against
    // the GO-50 locks before any test runs. The manifests dir is only
    // created when at least one file is carried.
    if !typed_units.is_empty() {
        let locks = LockRegistry::with_go50();
        let mut carried: Vec<(String, PathBuf)> = Vec::new();
        for unit in &ordered {
            if !unit.typed {
                continue;
            }
            for mf in find_unit_manifests(&cfg.workdir, state, unit)? {
                carried.push((unit.id.clone(), mf));
            }
        }
        carried.sort();
        if !carried.is_empty() {
            let manifests_dir = assembly_dir.join("manifests");
            std::fs::create_dir_all(&manifests_dir)
                .map_err(|e| io_err(manifests_dir.display().to_string(), e))?;
            let mut manifest_codons: Vec<String> = Vec::new();
            let mut seen_files: Vec<String> = Vec::new();
            for (unit_id, src_path) in &carried {
                let file_name = src_path
                    .file_name()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .into_owned();
                if seen_files.contains(&file_name) {
                    return Err(FactoryError::Assembly(format!(
                        "typed manifest file collision: {file_name} produced by more than one unit"
                    )));
                }
                seen_files.push(file_name.clone());
                let dest = manifests_dir.join(&file_name);
                let bytes = std::fs::read(src_path)
                    .map_err(|e| io_err(src_path.display().to_string(), e))?;
                // Validate the manifest JSON before it becomes part of
                // the assembly: well-formed + lock-valid, or the
                // assembly is refused with the file named.
                let value: serde_json::Value =
                    serde_json::from_slice(&bytes).map_err(|e| {
                        FactoryError::Assembly(format!(
                            "typed manifest {file_name} (unit {unit_id}) is not valid JSON: {e}"
                        ))
                    })?;
                let manifest = validate_manifest_v1_json(&value, &locks).map_err(|errs| {
                    let msgs: Vec<String> = errs.iter().map(|e| e.to_string()).collect();
                    FactoryError::Assembly(format!(
                        "typed manifest {file_name} (unit {unit_id}) failed validation: {}",
                        msgs.join("; ")
                    ))
                })?;
                manifest_codons.push(manifest.base.codon.clone());
                let mut h = Sha256::new();
                h.update(&bytes);
                artifact_hashes.push(format!("{:x}", h.finalize()));
                std::fs::write(&dest, &bytes)
                    .map_err(|e| io_err(dest.display().to_string(), e))?;
                manifest_files.push(format!("{unit_id}/{file_name}"));
            }
            // The carried manifests' codons must agree with the typed
            // units' declared codons (when every typed unit declares
            // one): a manifest for a codon no unit implements is drift.
            let declared: Vec<String> = typed_codons
                .values()
                .filter_map(|c| c.clone())
                .collect();
            if declared.len() == typed_units.len() {
                let mut a = manifest_codons;
                let mut b = declared;
                a.sort();
                b.sort();
                if a != b {
                    return Err(FactoryError::Assembly(format!(
                        "typed manifest codons {a:?} do not match declared unit codons {b:?}"
                    )));
                }
            }
        }
    }

    // 2. Generate assembly/Cargo.toml + src/lib.rs.
    write_assembly_manifest(&assembly_dir, &order.deps)?;
    let eff_refs: Vec<&WorkUnit> = effective_units.iter().collect();
    let lib_rs = generate_lib_rs(order, &eff_refs, &typed_codons);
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
        typed_units,
        manifest_files,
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

/// Locate a typed unit's `manifests/*.v1.json` in its worktree (same
/// worktree resolution as [`find_unit_source`]). Empty when the unit
/// produced no manifest files (the manifest then lives in code via
/// `manifest_v1()` only).
fn find_unit_manifests(
    workdir: &Path,
    state: &FactoryState,
    unit: &WorkUnit,
) -> Result<Vec<PathBuf>> {
    let wt_path: Option<PathBuf> = state
        .get(&unit.id)
        .and_then(|u| u.worktree.as_deref())
        .map(|w| {
            let p = Path::new(w);
            if p.is_absolute() {
                Ok(p.to_path_buf())
            } else {
                resolve_under(workdir, w)
            }
        })
        .transpose()?;
    match wt_path {
        Some(w) => Ok(find_manifest_files(&w)),
        None => Ok(Vec::new()),
    }
}

fn write_assembly_manifest(
    assembly_dir: &Path,
    deps: &[crate::typed::DepSpec],
) -> Result<()> {
    // organelle-core lives at <organelle>/core relative to this crate's tree;
    // locate it from the current executable's crate manifest is overkill —
    // instead resolve via the scheduler crate's own Cargo.toml location is
    // also fragile. Deterministic approach: the core dir is a sibling of the
    // factory dir two levels up from the scheduler; but workdir is arbitrary.
    // So: probe upward from the scheduler's compile-time manifest dir.
    let core_dir = core_dir_from_manifest();
    // OQ-1 fix: the work-order-declared extra deps ride alongside the
    // 8 defaults (the assembly crate compiles every unit source, so it
    // needs the union of the unit deps). A bad dep fails the assembly
    // with the reason named.
    let extra_deps = render_deps(deps).map_err(FactoryError::Assembly)?;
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
{extra_deps}"#,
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

/// Generate `assembly/src/lib.rs`: `pub mod` per unit + `build()` and/or
/// `build_typed()`.
/// The struct composed per unit is the one `assemble()` resolved via
/// `resolve_composed_struct` (the type implementing `Organelle`), NOT
/// necessarily the work order's declared struct name — see above.
/// Typed units compose via `build_typed() -> TypedDispatcher` (each
/// registered with `<Struct>::new()`); plain units via `build() ->
/// Composed` as before. An all-Composed order emits byte-identical
/// output to the pre-fix generator; an all-typed order emits only the
/// typed builder (plus a registration test). `typed_codons` maps unit
/// id → declared `CODON` (None when the unit declares none); the
/// generated test asserts the registered codon set only when every
/// typed unit declares one.
pub fn generate_lib_rs(
    order: &WorkOrder,
    units: &[&WorkUnit],
    typed_codons: &HashMap<String, Option<String>>,
) -> String {
    let mut out = String::new();
    out.push_str("//! Assembled organelle application — generated by organelle-factory.\n");
    out.push_str("//! Do not hand-edit; regenerate via the scheduler.\n\n");
    for u in units {
        out.push_str(&format!("pub mod {};\n", u.id));
    }
    out.push('\n');

    let composed: Vec<&&WorkUnit> = units.iter().filter(|u| !u.typed).collect();
    let typed: Vec<&&WorkUnit> = units.iter().filter(|u| u.typed).collect();

    if !composed.is_empty() {
        // member index per goal number (Composed members only)
        let idx_of: HashMap<u32, usize> = composed
            .iter()
            .enumerate()
            .map(|(i, u)| (u.goal_n, i))
            .collect();

        let layer = composed
            .first()
            .and_then(|u| u.inputs.first().map(|t| t.layer))
            .unwrap_or(Layer::Global);

        out.push_str("/// Build the composed organelle: all units wired in goal order.\n");
        out.push_str("pub fn build() -> organelle_core::Composed {\n");
        out.push_str(&format!(
            "    let mut composed = organelle_core::Composed::new(\"assembly\", organelle_core::Layer::{:?});\n",
            layer
        ));
        for u in &composed {
            out.push_str(&format!(
                "    composed.add(Box::new({}::{}));\n",
                u.id, u.struct_name
            ));
        }

        // Wiring edges: explicit WIRING: section, else sequential 0→1→2….
        // Emit only type-compatible edges between Composed members; the
        // rest get a comment explaining why. Edges touching a typed unit
        // are not Composed-wirable (different trait) and are skipped.
        let mut edges: Vec<(u32, usize, u32, usize)> = Vec::new();
        if order.wiring.is_empty() {
            for w in composed.windows(2) {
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
                    let from_u = composed[fi];
                    let to_u = composed[ti_idx];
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
    }

    if !typed.is_empty() {
        out.push_str("\n/// Build the typed dispatcher: all typed units registered in goal order.\n");
        out.push_str("pub fn build_typed() -> organelle_typed::TypedDispatcher {\n");
        out.push_str("    let dispatcher = organelle_typed::TypedDispatcher::new(\n");
        out.push_str("        organelle_host::Host::new(),\n");
        out.push_str("        organelle_typed::LockRegistry::with_go50(),\n");
        out.push_str("    );\n");
        for u in &typed {
            out.push_str(&format!(
                "    dispatcher.register_typed({}::{}::new()).expect(\"register typed {}\");\n",
                u.id, u.struct_name, u.id
            ));
        }
        out.push_str("    dispatcher\n}\n");

        // Registration test: the typed composition works end to end
        // (every typed unit registers; the registered codon set matches
        // the declared set when every unit declares one). Manifest
        // validation happens in the assembler, not here — the assembly
        // test never reads the manifests dir (no test-time races with
        // the units' manifest-emission tests).
        let mut declared: Vec<String> = Vec::new();
        let mut all_declared = true;
        for u in &typed {
            match typed_codons.get(&u.id).and_then(|c| c.clone()) {
                Some(c) => declared.push(c),
                None => {
                    all_declared = false;
                    break;
                }
            }
        }
        declared.sort();
        out.push_str("\n#[cfg(test)]\nmod typed_assembly_tests {\n");
        out.push_str("    #[test]\n");
        out.push_str("    fn typed_units_register() {\n");
        out.push_str("        let d = super::build_typed();\n");
        out.push_str("        let manifests = d.typed_manifests();\n");
        out.push_str(&format!(
            "        assert_eq!(manifests.len(), {}, \"expected {} typed units registered\");\n",
            typed.len(),
            typed.len()
        ));
        if all_declared {
            let want: Vec<String> = declared
                .iter()
                .map(|c| format!("\"{c}\".to_string()"))
                .collect();
            out.push_str(
                "        let mut codons: Vec<String> = manifests.iter().map(|m| m.base.codon.clone()).collect(); codons.sort();\n",
            );
            out.push_str(&format!(
                "        assert_eq!(codons, vec![{}]);\n",
                want.join(", ")
            ));
        }
        out.push_str("    }\n}\n");
    }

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
            typed: false,
            deps: Vec::new(),
        }
    }

    fn empty_codons() -> HashMap<String, Option<String>> {
        HashMap::new()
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
        let src = generate_lib_rs(&order, &[&u1, &u2], &empty_codons());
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
        let src = generate_lib_rs(&order, &[&u1, &u2], &empty_codons());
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
        let src = generate_lib_rs(&order, &[&u1, &u2], &empty_codons());
        assert!(src.contains("composed.wire(0, 0, 1, 0)"));
    }

    #[test]
    fn lib_rs_typed_only_emits_typed_builder() {
        let order = parse(
            "T\nDEPS:\norganelle-typed = path:/home/hatch/workspace/organelles/crates/organelle-typed\nTYPED:\n1\n1. Typed",
        )
        .unwrap();
        let mut u1 = unit("u1", 1, "ProbeAdapter");
        u1.typed = true;
        let mut codons = HashMap::new();
        codons.insert("u1".to_string(), Some("pb".to_string()));
        let src = generate_lib_rs(&order, &[&u1], &codons);
        assert!(src.contains("pub mod u1;"));
        assert!(!src.contains("pub fn build() -> organelle_core::Composed"));
        assert!(src.contains("pub fn build_typed() -> organelle_typed::TypedDispatcher"));
        assert!(src.contains("dispatcher.register_typed(u1::ProbeAdapter::new())"));
        assert!(src.contains("mod typed_assembly_tests"));
        assert!(src.contains("assert_eq!(manifests.len(), 1"));
        assert!(src.contains("\"pb\".to_string()"));
    }

    #[test]
    fn lib_rs_mixed_emits_both_builders() {
        let order = parse(
            "T\nDEPS:\norganelle-typed = path:/home/hatch/workspace/organelles/crates/organelle-typed\nTYPED:\n2\n1. Plain\n2. Typed",
        )
        .unwrap();
        let u1 = unit("u1", 1, "Echo");
        let mut u2 = unit("u2", 2, "ProbeAdapter");
        u2.typed = true;
        let src = generate_lib_rs(&order, &[&u1, &u2], &empty_codons());
        assert!(src.contains("pub fn build() -> organelle_core::Composed"));
        assert!(src.contains("pub fn build_typed() -> organelle_typed::TypedDispatcher"));
        // No declared codons: count-only assertions, no codon vec.
        assert!(!src.contains("let codons: Vec<String>"));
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

    /// A minimal real typed organelle (Ping, codon "pb"), following
    /// ref-typed-hash. Used by the typed assembly tests.
    const TYPED_UNIT_SRC: &str = r#"
use organelle_host::HostRef;
use organelle_manifest::{
    Authority, Contract, MutationClass, OrganelleManifest, ReceiptPolicy, Transport, Valence,
    MANIFEST_SCHEMA_VERSION, RECEIPT_ALGORITHM,
};
use organelle_typed::{
    ClaimTruth, EnvironmentCapsule, OntologyDeclarations, OrganelleManifestV1,
    PayloadProvenance, TypedContract, TypedError, TypedOrganelle, TypedOutcome,
};
use serde::{Deserialize, Serialize};

pub const CODON: &str = "pb";
pub const VERSION: &str = "0.1.0";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PingInput {
    pub text: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum PingOutput {
    Ping { echo: String },
}

pub fn manifest_v1() -> OrganelleManifestV1 {
    OrganelleManifestV1::from_base(
        OrganelleManifest {
            schema_version: MANIFEST_SCHEMA_VERSION.to_string(),
            name: "typed-probe".to_string(),
            codon: CODON.to_string(),
            version: VERSION.to_string(),
            description: "test typed probe organelle".to_string(),
            contracts: vec![Contract {
                op: "ping".to_string(),
                description: "echo text".to_string(),
                input_schema: serde_json::json!({
                    "type": "object", "required": ["text"],
                    "properties": {"text": {"type": "string"}}
                }),
                mutation_class: None,
                required_capability: None,
            }],
            authority: Authority {
                mutation_class: MutationClass::ReadOnly,
                declared_valence: Valence::Candidate,
                required_capability: None,
                granted_capabilities: vec![],
            },
            transports: Transport::all().to_vec(),
            receipt_policy: ReceiptPolicy {
                content_addressed: true,
                algorithm: RECEIPT_ALGORITHM.to_string(),
                chain: true,
            },
        },
        OntologyDeclarations {
            go: vec!["TOOL".to_string(), "PROCESS".to_string()],
            domain: vec![],
            client: vec![],
        },
        vec![TypedContract {
            op: "ping".to_string(),
            input_type: "PingInput".to_string(),
            output_type: "PingOutput::Ping".to_string(),
            output_schema: serde_json::json!({
                "type": "object",
                "required": ["echo"],
                "properties": {"echo": {"type": "string"}}
            }),
        }],
    )
}

pub struct ProbeAdapter;

impl ProbeAdapter {
    pub fn new() -> Self {
        Self
    }
}

impl TypedOrganelle for ProbeAdapter {
    type Input = PingInput;
    type Output = PingOutput;

    fn manifest_v1(&self) -> OrganelleManifestV1 {
        manifest_v1()
    }

    fn handle_typed(
        &self,
        _capsule: &EnvironmentCapsule,
        _host: &dyn HostRef,
        op: &str,
        input: PingInput,
    ) -> Result<TypedOutcome<PingOutput>, TypedError> {
        if op != "ping" {
            return Err(TypedError::not_found(format!("unknown op {op}")));
        }
        let truth = ClaimTruth::proven(
            "echo returns its input unchanged; recomputation reproduces it",
        );
        let input_value = serde_json::to_value(&input)
            .map_err(|e| TypedError::internal(format!("cannot serialize typed input: {e}")))?;
        let provenance =
            PayloadProvenance::computed_locally(&input_value, format!("{CODON}@{VERSION}"));
        Ok(TypedOutcome {
            output: PingOutput::Ping { echo: input.text },
            truth,
            provenance,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use organelle_typed::{LockRegistry, TypedDispatcher};

    #[test]
    fn ping_roundtrip() {
        let d = TypedDispatcher::new(organelle_host::Host::new(), LockRegistry::with_go50());
        d.register_typed(ProbeAdapter::new()).unwrap();
        let ok = d
            .dispatch(organelle_typed::InvocationEnvelope::native(
                "test",
                "pb",
                "ping",
                serde_json::json!({"text": "hi"}),
            ))
            .unwrap();
        assert_eq!(ok.output["echo"], serde_json::json!("hi"));
    }
}
"#;

    /// The checked-in manifest for the typed fixture, mirroring
    /// ref-typed-hash's `manifests/typed-hash.v1.json` serialization
    /// (snake_case enums, `schema_version` "1", transports in order).
    const TYPED_MANIFEST_JSON: &str = r#"{"base":{"authority":{"declared_valence":"candidate","granted_capabilities":[],"mutation_class":"read_only","required_capability":null},"codon":"pb","contracts":[{"description":"echo text","input_schema":{"properties":{"text":{"type":"string"}},"required":["text"],"type":"object"},"op":"ping"}],"description":"test typed probe organelle","name":"typed-probe","receipt_policy":{"algorithm":"sha256","chain":true,"content_addressed":true},"schema_version":"1","transports":["native","unix_socket","mcp","rest"],"version":"0.1.0"},"ontology":{"client":[],"domain":[],"go":["TOOL","PROCESS"]},"schema_version":"typed-1","typed_contracts":[{"input_type":"PingInput","op":"ping","output_schema":{"properties":{"echo":{"type":"string"}},"required":["echo"],"type":"object"},"output_type":"PingOutput::Ping"}]}"#;

    const TYPED_ORDER: &str = "T\nDEPS:\norganelle-typed = path:/home/hatch/workspace/organelles/crates/organelle-typed\norganelle-host = path:/home/hatch/workspace/organelles/crates/organelle-host\norganelle-manifest = path:/home/hatch/workspace/organelles/crates/organelle-manifest\nTYPES:\n1: struct=ProbeAdapter; in=%global:Text; out=%global:Text\nTYPED:\n1\n1. Typed probe adapter";

    /// Stage a one-unit typed job: receipt + worktree source + optional
    /// manifest file, state Done. Returns the parsed order, units, and
    /// state for `assemble()`.
    fn stage_typed_job(
        workdir: &Path,
        unit_src: &str,
        manifest_json: Option<&str>,
    ) -> (WorkOrder, Vec<WorkUnit>, FactoryState) {
        let order = parse(TYPED_ORDER).unwrap();
        let units = crate::partition::partition(&order).unwrap();
        assert_eq!(units.len(), 1);
        assert!(units[0].typed);

        std::fs::create_dir_all(workdir.join("receipts/units")).unwrap();
        std::fs::create_dir_all(workdir.join("worktrees/u1/manifests")).unwrap();
        let src_path = workdir.join("worktrees/u1/u1.rs");
        std::fs::write(&src_path, unit_src).unwrap();
        if let Some(m) = manifest_json {
            std::fs::write(workdir.join("worktrees/u1/manifests/pb.v1.json"), m).unwrap();
        }
        let receipt = WorkerReceipt {
            unit_id: "u1".to_string(),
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
            workdir.join("receipts/units/u1.receipt.json"),
            serde_json::to_string(&receipt).unwrap(),
        )
        .unwrap();

        let mut state = FactoryState::open(&workdir.join("state.json"), &["u1".into()]).unwrap();
        state.transition("u1", UnitStatus::Done).unwrap();
        state
            .set_receipt(
                "u1",
                &workdir
                    .join("receipts/units/u1.receipt.json")
                    .to_string_lossy(),
            )
            .unwrap();
        state
            .set_worktree("u1", &workdir.join("worktrees/u1").to_string_lossy())
            .unwrap();
        (order, units, state)
    }

    /// Full typed assembly run: real typed unit + carried manifest →
    /// `cargo test` passes, typed builder emitted, receipt records the
    /// typed units and manifest files.
    #[test]
    fn assemble_typed_unit_end_to_end() {
        let dir = tempfile::tempdir().unwrap();
        let workdir = dir.path();
        let (order, units, state) =
            stage_typed_job(workdir, TYPED_UNIT_SRC, Some(TYPED_MANIFEST_JSON));

        let cfg = AssembleConfig::new(workdir.to_path_buf());
        let receipt = assemble(&cfg, &order, &units, &state).unwrap();
        assert!(receipt.test_pass, "tail:\n{}", receipt.test_output_tail);
        assert_eq!(receipt.typed_units, vec!["u1".to_string()]);
        assert_eq!(receipt.manifest_files, vec!["u1/pb.v1.json".to_string()]);
        assert!(workdir.join("assembly/manifests/pb.v1.json").exists());
        let lib_rs = std::fs::read_to_string(workdir.join("assembly/src/lib.rs")).unwrap();
        assert!(lib_rs.contains("build_typed"));
        assert!(!lib_rs.contains("pub fn build() -> organelle_core::Composed"));
        // The assembly manifest carries the declared path deps.
        let manifest = std::fs::read_to_string(workdir.join("assembly/Cargo.toml")).unwrap();
        assert!(manifest.contains("organelle-typed"));
        assert!(manifest.contains("organelle-host"));
        // Deterministic plan hash across runs.
        let receipt2 = assemble(&cfg, &order, &units, &state).unwrap();
        assert_eq!(receipt.plan_hash, receipt2.plan_hash);
    }

    /// The OQ-1 green-stub hole, closed: a plain Organelle unit ordered
    /// as typed FAILS assembly with the typedness error named — even
    /// though its worker receipt claims test_pass=true.
    #[test]
    fn assemble_refuses_typed_stub() {
        let dir = tempfile::tempdir().unwrap();
        let workdir = dir.path();
        let (order, units, state) = stage_typed_job(workdir, UNIT_SRC, None);

        let cfg = AssembleConfig::new(workdir.to_path_buf());
        let err = assemble(&cfg, &order, &units, &state).unwrap_err();
        match err {
            FactoryError::Typedness(msg) => {
                assert!(msg.contains("u1"), "{msg}");
                assert!(msg.contains("typedness check failed"), "{msg}");
            }
            other => panic!("expected Typedness error, got {other:?}"),
        }
    }

    /// A carried manifest that fails validation refuses the assembly,
    /// with the file named.
    #[test]
    fn assemble_refuses_invalid_typed_manifest() {
        let dir = tempfile::tempdir().unwrap();
        let workdir = dir.path();
        let bad = TYPED_MANIFEST_JSON.replace("\"TOOL\"", "\"NOT_A_GO_TERM\"");
        let (order, units, state) = stage_typed_job(workdir, TYPED_UNIT_SRC, Some(&bad));

        let cfg = AssembleConfig::new(workdir.to_path_buf());
        let err = assemble(&cfg, &order, &units, &state).unwrap_err();
        match err {
            FactoryError::Assembly(msg) => {
                assert!(msg.contains("pb.v1.json"), "{msg}");
            }
            other => panic!("expected Assembly error, got {other:?}"),
        }
    }

    #[test]
    fn parse_test_counts_sums_targets() {
        let out = "running 2 tests\ntest a ... ok\ntest b ... ok\n\ntest result: ok. 2 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s\n\nrunning 1 test\ntest c ... FAILED\n\ntest result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.02s\n";
        assert_eq!(parse_test_counts(out), (2, 1));
        assert_eq!(parse_test_counts("no summary here"), (0, 0));
    }
}
