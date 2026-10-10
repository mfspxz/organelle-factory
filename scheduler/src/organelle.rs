//! factory-dispatch (`fx`) + factory-assemble (`fa`) as native Tier A organelles.
//!
//! Wave 4b-1 organelle migration (corrected doctrine: decompose the ACTUAL
//! capability units, map-or-design per unit, justified — see
//! `organelles/MAPPING.md`).
//!
//! These are thin capability-contract wrappers: `manifest()` declares the
//! contract, `handle()` delegates to the existing pipeline modules
//! (`parser` / `partition` / `state` / `dispatch` / `assemble`). The
//! computation is unchanged; this file only adds the contract, the
//! capability gates, and host registration.

use organelle_host::{CallContext, HostRef, Organelle, OrganelleError};
use organelle_manifest::{
    Authority, Contract, MutationClass, OrganelleManifest, ReceiptPolicy, Transport, Valence,
    MANIFEST_SCHEMA_VERSION, RECEIPT_ALGORITHM,
};
use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::Arc;

use crate::assemble::{self, AssembleConfig};
use crate::dispatch::{self, DispatchConfig};
use crate::parser;
use crate::partition;
use crate::state::FactoryState;

fn fail(e: impl std::fmt::Display) -> OrganelleError {
    OrganelleError::failed(format!("{e}"))
}

fn req_str<'a>(input: &'a Value, key: &str) -> Result<&'a str, OrganelleError> {
    input
        .get(key)
        .and_then(|v| v.as_str())
        .ok_or_else(|| OrganelleError::failed(format!("missing required input: {key}")))
}

fn opt_u64(input: &Value, key: &str) -> Option<u64> {
    input.get(key).and_then(|v| v.as_u64())
}

fn opt_str(input: &Value, key: &str) -> Option<String> {
    input
        .get(key)
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
}

fn rules_of(input: &Value) -> Vec<String> {
    input
        .get("rules")
        .and_then(|v| v.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(|s| s.to_string()))
                .collect()
        })
        .unwrap_or_default()
}

fn receipt_policy() -> ReceiptPolicy {
    ReceiptPolicy {
        content_addressed: true,
        algorithm: RECEIPT_ALGORITHM.to_string(),
        chain: true,
    }
}

// ============================================================================
// factory-dispatch (fx)
// ============================================================================

fn factory_dispatch_manifest() -> OrganelleManifest {
    OrganelleManifest {
        schema_version: MANIFEST_SCHEMA_VERSION.to_string(),
        name: "factory-dispatch".to_string(),
        codon: "fx".to_string(),
        version: "0.1.0".to_string(),
        description: "deterministic work-order dispatch: parse -> partition -> FIFO queue -> isolated LLM worker subprocesses (organelle)".to_string(),
        contracts: vec![
            Contract {
                op: "plan".to_string(),
                description: "parse a work order and partition it into bounded typed work units (pure, no side effects)".to_string(),
                input_schema: json!({"type":"object","required":["work_order_text"],"properties":{"work_order_text":{"type":"string"}}}),
                mutation_class: Some(MutationClass::ReadOnly),
                required_capability: None,
            },
            Contract {
                op: "dispatch_round".to_string(),
                description: "dispatch one FIFO round of pending units: isolated worktree + worker subprocess per unit, hard timeouts, outcomes persisted".to_string(),
                input_schema: json!({"type":"object","required":["workdir","work_order_text"],"properties":{"workdir":{"type":"string"},"work_order_text":{"type":"string"},"rules":{"type":"array","items":{"type":"string"}},"parallel":{"type":"integer","minimum":1},"unit_timeout_secs":{"type":"integer","minimum":1},"test_cmd":{"type":"string"},"input_hash":{"type":"string"}}}),
                mutation_class: Some(MutationClass::Write),
                required_capability: Some("factory.dispatch".to_string()),
            },
            Contract {
                op: "queue_status".to_string(),
                description: "read the persisted FIFO queue state for a workdir".to_string(),
                input_schema: json!({"type":"object","required":["workdir"],"properties":{"workdir":{"type":"string"}}}),
                mutation_class: Some(MutationClass::ReadOnly),
                required_capability: None,
            },
        ],
        authority: Authority {
            mutation_class: MutationClass::Write,
            declared_valence: Valence::Candidate,
            required_capability: None,
            granted_capabilities: vec![],
        },
        transports: vec![Transport::Native, Transport::UnixSocket],
        receipt_policy: receipt_policy(),
    }
}

fn op_plan(input: &Value) -> Result<Value, OrganelleError> {
    let text = req_str(input, "work_order_text")?;
    let order = parser::parse(text).map_err(fail)?;
    let units = partition::partition(&order).map_err(fail)?;
    let goals: Vec<Value> = order
        .goals
        .iter()
        .map(|g| {
            json!({"number": g.n, "text": g.text})
        })
        .collect();
    Ok(json!({
        "title": order.title,
        "goals": goals,
        "rules": order.rules,
        "units": units,
    }))
}

fn op_dispatch_round(input: &Value) -> Result<Value, OrganelleError> {
    let workdir = PathBuf::from(req_str(input, "workdir")?);
    // The scheduler binary creates the workdir; the organelle does the same.
    std::fs::create_dir_all(&workdir).map_err(|e| fail(format!("create workdir: {e}")))?;
    let text = req_str(input, "work_order_text")?;
    let order = parser::parse(text).map_err(fail)?;
    let units = partition::partition(&order).map_err(fail)?;
    let unit_ids: Vec<String> = units.iter().map(|u| u.id.clone()).collect();
    let mut state =
        FactoryState::open(&workdir.join("state.json"), &unit_ids).map_err(fail)?;

    let mut cfg = DispatchConfig::new(workdir);
    if let Some(p) = opt_u64(input, "parallel") {
        cfg.parallel = p as usize;
    }
    if let Some(t) = opt_u64(input, "unit_timeout_secs") {
        cfg.unit_timeout_secs = t;
    }
    if let Some(t) = opt_str(input, "test_cmd") {
        cfg.test_cmd = t;
    }
    cfg.input_hash = opt_str(input, "input_hash");

    let rules = rules_of(input);
    let outcomes = dispatch::dispatch_round(&cfg, &mut state, &units, &rules).map_err(fail)?;
    let out: Vec<Value> = outcomes
        .iter()
        .map(|o| {
            json!({
                "unit_id": o.unit_id,
                "provider": o.provider,
                "status": o.status,
                "worktree": o.worktree,
                "receipt_path": o.receipt_path,
                "note": o.note,
            })
        })
        .collect();
    Ok(json!({ "outcomes": out }))
}

fn op_queue_status(input: &Value) -> Result<Value, OrganelleError> {
    let workdir = PathBuf::from(req_str(input, "workdir")?);
    let state_path = workdir.join("state.json");
    let state = FactoryState::load(&state_path).map_err(fail)?;
    let units: Vec<Value> = state
        .units()
        .iter()
        .map(|u| json!({"id": u.id, "status": u.status}))
        .collect();
    Ok(json!({ "units": units }))
}

pub struct FactoryDispatch {
    manifest: OrganelleManifest,
}

pub fn factory_dispatch_organelle() -> Arc<dyn Organelle> {
    Arc::new(FactoryDispatch {
        manifest: factory_dispatch_manifest(),
    })
}

impl Organelle for FactoryDispatch {
    fn manifest(&self) -> OrganelleManifest {
        self.manifest.clone()
    }

    fn handle(
        &self,
        _ctx: &CallContext,
        _host: &dyn HostRef,
        op: &str,
        input: Value,
    ) -> Result<Value, OrganelleError> {
        match op {
            "plan" => op_plan(&input),
            "dispatch_round" => op_dispatch_round(&input),
            "queue_status" => op_queue_status(&input),
            _ => Err(OrganelleError::not_found(format!(
                "unknown op: {op}"
            ))),
        }
    }
}

// ============================================================================
// factory-assemble (fa)
// ============================================================================

fn factory_assemble_manifest() -> OrganelleManifest {
    OrganelleManifest {
        schema_version: MANIFEST_SCHEMA_VERSION.to_string(),
        name: "factory-assemble".to_string(),
        codon: "fa".to_string(),
        version: "0.1.0".to_string(),
        description: "deterministic assembly: collect unit sources -> wire into one Composed organelle -> cargo test -> plan_hash receipt (organelle)".to_string(),
        contracts: vec![
            Contract {
                op: "preview".to_string(),
                description: "dry-run: ordered unit list and queue readiness for a workdir, no side effects".to_string(),
                input_schema: json!({"type":"object","required":["workdir","work_order_text"],"properties":{"workdir":{"type":"string"},"work_order_text":{"type":"string"}}}),
                mutation_class: Some(MutationClass::ReadOnly),
                required_capability: None,
            },
            Contract {
                op: "assemble".to_string(),
                description: "assemble all done units into <workdir>/assembly, run cargo test, emit the plan_hash receipt".to_string(),
                input_schema: json!({"type":"object","required":["workdir","work_order_text"],"properties":{"workdir":{"type":"string"},"work_order_text":{"type":"string"},"input_hash":{"type":"string"},"cargo_test_timeout_secs":{"type":"integer","minimum":1}}}),
                mutation_class: Some(MutationClass::Write),
                required_capability: Some("factory.assemble".to_string()),
            },
        ],
        authority: Authority {
            mutation_class: MutationClass::Write,
            declared_valence: Valence::Candidate,
            required_capability: None,
            granted_capabilities: vec![],
        },
        transports: vec![Transport::Native, Transport::UnixSocket],
        receipt_policy: receipt_policy(),
    }
}

fn op_preview(input: &Value) -> Result<Value, OrganelleError> {
    let workdir = PathBuf::from(req_str(input, "workdir")?);
    let text = req_str(input, "work_order_text")?;
    let order = parser::parse(text).map_err(fail)?;
    let mut units = partition::partition(&order).map_err(fail)?;
    units.sort_by_key(|u| u.goal_n);
    let state_path = workdir.join("state.json");
    let (statuses, all_done) = match FactoryState::load(&state_path) {
        Ok(state) => {
            let done = state.all_done();
            let rows: Vec<Value> = units
                .iter()
                .map(|u| {
                    let s = state
                        .get(&u.id)
                        .map(|r| serde_json::to_value(r.status).unwrap_or(Value::Null))
                        .unwrap_or(Value::Null);
                    json!({"id": u.id.clone(), "status": s})
                })
                .collect();
            (rows, done)
        }
        Err(_) => (vec![], false),
    };
    Ok(json!({
        "units": units.iter().map(|u| &u.id).collect::<Vec<_>>(),
        "statuses": statuses,
        "all_done": all_done,
        "ready": all_done,
    }))
}

fn op_assemble(input: &Value) -> Result<Value, OrganelleError> {
    let workdir = PathBuf::from(req_str(input, "workdir")?);
    let text = req_str(input, "work_order_text")?;
    let order = parser::parse(text).map_err(fail)?;
    let units = partition::partition(&order).map_err(fail)?;
    let state = FactoryState::load(&workdir.join("state.json")).map_err(fail)?;

    let mut cfg = AssembleConfig::new(workdir);
    if let Some(t) = opt_u64(input, "cargo_test_timeout_secs") {
        cfg.cargo_test_timeout_secs = t;
    }
    cfg.input_hash = opt_str(input, "input_hash");

    let receipt = assemble::assemble(&cfg, &order, &units, &state).map_err(fail)?;
    serde_json::to_value(&receipt).map_err(fail)
}

pub struct FactoryAssemble {
    manifest: OrganelleManifest,
}

pub fn factory_assemble_organelle() -> Arc<dyn Organelle> {
    Arc::new(FactoryAssemble {
        manifest: factory_assemble_manifest(),
    })
}

impl Organelle for FactoryAssemble {
    fn manifest(&self) -> OrganelleManifest {
        self.manifest.clone()
    }

    fn handle(
        &self,
        _ctx: &CallContext,
        _host: &dyn HostRef,
        op: &str,
        input: Value,
    ) -> Result<Value, OrganelleError> {
        match op {
            "preview" => op_preview(&input),
            "assemble" => op_assemble(&input),
            _ => Err(OrganelleError::not_found(format!(
                "unknown op: {op}"
            ))),
        }
    }
}
