use organelle_core::{Layer, MutationClass, Organelle, OrganelleError, TypeRef, TypedValue};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActionKind {
    Reconcile,
    ResetUnit,
    Relaunch,
    FreeTargets,
    SwitchTargetDir,
    WaitGreenWindow,
    VerifyReceipt,
    Redispatch,
    AlertParent,
    SweepTmp,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RepairAction {
    pub kind: ActionKind,
    pub job: String,
    pub unit: Option<String>,
    pub reason: String,
    pub evidence: Vec<String>,
    #[serde(default)]
    pub params: serde_json::Value,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlannerInput {
    pub job: String,
    pub mode: String,
    pub scheduler_alive: bool,
    pub scheduler_cpu_delta: Option<i64>,
    pub state_mtime_age_secs: i64,
    pub receipt_mtime_age_secs: i64,
    pub drift_kinds: Vec<String>,
    pub failed_units: Vec<String>,
    pub failed_classes: Vec<String>,
    /// D-4: parallel to failed_units/failed_classes — the
    /// recorded verifier reject for each failed unit (verbatim
    /// reasons), or Value::Null when none. Serde-default so
    /// older inputs without the field still load.
    #[serde(default)]
    pub failed_evidence: Vec<serde_json::Value>,
    pub probe_verdict: String,
    pub scheduler_kills_24h: i64,
    pub repairs_24h: i64,
    pub redispatches_for_unit: Vec<String>,
    pub stuck_secs: i64,
    pub has_non_terminal: bool,
    pub scheduler_count: i64,
    pub last_repair_ts: Option<i64>,
    pub now_unix: i64,
    pub orphan_tmp_files: Vec<String>,
    pub startup_death: bool,
    pub startup_deaths_24h: i64,
    pub new_receipts: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RepairPlanOutput {
    pub job: String,
    pub mode: String,
    pub actions: Vec<RepairAction>,
    pub alerts: Vec<String>,
    pub executable: bool,
    pub half_open_probe: bool,
}

#[derive(Debug, thiserror::Error)]
pub enum PlannerError {
    #[error("unknown mode {0:?}: want dry-run|armed")]
    UnknownMode(String),
    #[error("unknown probe verdict {0:?}")]
    UnknownProbe(String),
    #[error("unknown failure class {0:?}")]
    UnknownClass(String),
    #[error("failed_units and failed_classes length mismatch")]
    LengthMismatch,
}

pub const MAX_FREE_BYTES_PER_SWEEP: u64 = 524288000;
pub const HALF_OPEN_COOLDOWN_SECS: i64 = 21600;
pub const BACKOFF_WINDOW_SECS: i64 = 86400;

pub fn backoff_secs(repairs_24h: i64) -> i64 {
    match repairs_24h {
        0 => 300,
        1 => 900,
        2 => 2700,
        _ => -1,
    }
}

pub fn backoff_remaining_secs(repairs_24h: i64, last_repair_ts: Option<i64>, now_unix: i64) -> i64 {
    if repairs_24h >= 3 {
        return -1;
    }
    if repairs_24h == 0 {
        return 0;
    }
    let t = match last_repair_ts {
        Some(t) => t,
        None => return 0,
    };
    let required = backoff_secs(repairs_24h - 1);
    let elapsed = now_unix - t;
    if elapsed >= required {
        0
    } else {
        required - elapsed
    }
}

fn known_probe(v: &str) -> bool {
    matches!(
        v,
        "green" | "red_eperm" | "red_edquot" | "red_enospc" | "red_readback" | "red_other"
    )
}

fn known_class(v: &str) -> bool {
    matches!(
        v,
        "timeout"
            | "test_fail"
            | "verify_reject"
            | "generate_fail"
            | "environment_io"
            | "typedness_fail"
            | "scope_reject"
            | "crate_setup_fail"
            | "collect_fail"
            | "unknown"
    )
}

fn action(
    kind: ActionKind,
    job: &str,
    unit: Option<String>,
    reason: &str,
    params: serde_json::Value,
) -> RepairAction {
    RepairAction {
        kind,
        job: job.to_string(),
        unit,
        reason: reason.to_string(),
        evidence: Vec::new(),
        params,
    }
}

/// D-4: flatten a failed_evidence Value into the ResetUnit
/// action's evidence strings, keeping the verifier's reasons
/// verbatim. A record object contributes its "reasons" string;
/// a bare string contributes itself; anything else non-null
/// contributes its JSON rendering; Null contributes nothing.
fn evidence_strings(v: &serde_json::Value) -> Vec<String> {
    match v {
        serde_json::Value::Null => Vec::new(),
        serde_json::Value::String(s) => vec![s.clone()],
        serde_json::Value::Object(m) => match m.get("reasons") {
            Some(serde_json::Value::String(s)) => vec![s.clone()],
            _ => vec![v.to_string()],
        },
        other => vec![other.to_string()],
    }
}

pub fn plan(input: &PlannerInput) -> Result<RepairPlanOutput, PlannerError> {
    if input.mode != "dry-run" && input.mode != "armed" {
        return Err(PlannerError::UnknownMode(input.mode.clone()));
    }
    if !known_probe(&input.probe_verdict) {
        return Err(PlannerError::UnknownProbe(input.probe_verdict.clone()));
    }
    for c in &input.failed_classes {
        if !known_class(c) {
            return Err(PlannerError::UnknownClass(c.clone()));
        }
    }
    if input.failed_units.len() != input.failed_classes.len() {
        return Err(PlannerError::LengthMismatch);
    }

    let job = input.job.as_str();
    let mut actions: Vec<RepairAction> = Vec::new();
    let mut alerts: Vec<String> = Vec::new();
    let mut half_open_probe = false;
    let mut gated = false;

    // D-5: a `failed_receipt_passed` drift for a unit with a live
    // verify_reject record is the EXPECTED signature of a pending
    // re-dispatch — the D-4 reject marks the unit failed while its
    // receipt still claims pass — so it must not gate rule 6
    // behind the rule-4 drift alert (pre-fix, the reject loop was
    // unreachable end to end: the drift always exists for a
    // verify_reject unit). The exemption is targeted: it fires
    // only when a failed unit carries class `verify_reject`
    // (assigned by the CLI iff a live reject record matches the
    // unit's current receipt sha), and it exempts ONLY that drift
    // kind — every other drift kind, and `failed_receipt_passed`
    // with no live reject, still alert. SPEC §5.6 (no path from a
    // substantive Tier-2 REJECT to the unit staying done)
    // governs here: the drift alert exists to forbid
    // reconcile-under-live-scheduler, and rule 6 is a reset +
    // re-dispatch, not a reconcile. Rule 3 needs no change: a
    // verify_reject unit is failed, so its condition already
    // holds; the dead-scheduler half of D-5 is fixed in the
    // Reconcile arm (CLI), which skips rejected units.
    let has_verify_reject = input
        .failed_classes
        .iter()
        .any(|c| c == "verify_reject");
    let drift_gate: Vec<&String> = input
        .drift_kinds
        .iter()
        .filter(|k| !(has_verify_reject && k.as_str() == "failed_receipt_passed"))
        .collect();

    // (1) budget gate
    if input.repairs_24h >= 3 {
        let half_open = match input.last_repair_ts {
            Some(t) => input.now_unix - t >= HALF_OPEN_COOLDOWN_SECS,
            None => false,
        };
        if half_open {
            half_open_probe = true;
        } else {
            actions.push(action(
                ActionKind::AlertParent,
                job,
                None,
                "repair budget exhausted (3/24h)",
                serde_json::Value::Null,
            ));
            alerts.push("budget".to_string());
            gated = true;
        }
    }

    // (1c) backoff gate
    if !gated && (input.repairs_24h == 1 || input.repairs_24h == 2) {
        if let Some(t) = input.last_repair_ts {
            let required = backoff_secs(input.repairs_24h - 1);
            let elapsed = input.now_unix - t;
            if elapsed < required {
                let remaining = required - elapsed;
                actions.push(action(
                    ActionKind::AlertParent,
                    job,
                    None,
                    &format!("backoff not elapsed: {}s remaining", remaining),
                    serde_json::Value::Null,
                ));
                alerts.push("backoff".to_string());
                gated = true;
            }
        }
    }

    if !gated {
        // (2) overlay probe
        if input.probe_verdict != "green" {
            actions.push(action(
                ActionKind::FreeTargets,
                job,
                None,
                "overlay probe red",
                serde_json::json!({ "max_bytes": MAX_FREE_BYTES_PER_SWEEP }),
            ));
            actions.push(action(
                ActionKind::SwitchTargetDir,
                job,
                None,
                "fresh per-job target",
                serde_json::Value::Null,
            ));
            actions.push(action(
                ActionKind::WaitGreenWindow,
                job,
                None,
                "re-probe next sweep",
                serde_json::Value::Null,
            ));
        } else if !input.scheduler_alive
            && (!input.drift_kinds.is_empty()
                || !input.failed_units.is_empty()
                || input.has_non_terminal)
        {
            // (3) dead scheduler
            if input.startup_death && input.startup_deaths_24h >= 3 {
                actions.push(action(
                    ActionKind::AlertParent,
                    job,
                    None,
                    "scheduler died in startup 3 times in 24h — the launch itself is broken, human decides",
                    serde_json::Value::Null,
                ));
                alerts.push("startup-budget".to_string());
                gated = true;
            } else if input.scheduler_count >= 3 {
                actions.push(action(
                    ActionKind::Reconcile,
                    job,
                    None,
                    "scheduler dead, receipts authoritative",
                    serde_json::Value::Null,
                ));
                actions.push(action(
                    ActionKind::AlertParent,
                    job,
                    None,
                    "3 schedulers already running (estate cap) — relaunch deferred to the next sweep",
                    serde_json::Value::Null,
                ));
            } else {
                actions.push(action(
                    ActionKind::Reconcile,
                    job,
                    None,
                    "scheduler dead, receipts authoritative",
                    serde_json::Value::Null,
                ));
                let relaunch_reason = if input.startup_death {
                    "restart from reconciled state (startup-phase death)"
                } else {
                    "restart from reconciled state"
                };
                actions.push(action(
                    ActionKind::Relaunch,
                    job,
                    None,
                    relaunch_reason,
                    serde_json::Value::Null,
                ));
            }
        } else if input.scheduler_alive && !drift_gate.is_empty() {
            // (4) drift under live scheduler (D-5: drift_gate
            // excludes `failed_receipt_passed` for units with a
            // live verify_reject record — see above)
            actions.push(action(
                ActionKind::AlertParent,
                job,
                None,
                "drift under live scheduler — reconcile forbidden (race with scheduler memory)",
                serde_json::Value::Null,
            ));
        } else if input.scheduler_alive
            && input.state_mtime_age_secs > input.stuck_secs
            && input.receipt_mtime_age_secs > input.stuck_secs
            && input.scheduler_cpu_delta == Some(0)
        {
            // (5) stuck
            if input.scheduler_kills_24h >= 1 {
                actions.push(action(
                    ActionKind::AlertParent,
                    job,
                    None,
                    "stuck again after a kill — alert only",
                    serde_json::Value::Null,
                ));
            } else {
                actions.push(action(
                    ActionKind::AlertParent,
                    job,
                    None,
                    "stuck job needs diagnosis (provider/overlay/logs) before any kill",
                    serde_json::Value::Null,
                ));
            }
        } else {
            // (6) failed units
            for (i, unit) in input.failed_units.iter().enumerate() {
                let class = input.failed_classes[i].as_str();
                let already = input.redispatches_for_unit.iter().any(|u| u == unit);
                match class {
                    // D-4: verify_reject is treated EXACTLY like
                    // test_fail for re-dispatch (once; second time
                    // -> alert), with the recorded verifier reasons
                    // attached to the ResetUnit action.
                    "timeout" | "test_fail" | "generate_fail" | "verify_reject" => {
                        if already {
                            let reason = match class {
                                "timeout" => "unit already re-dispatched once",
                                "test_fail" | "verify_reject" => {
                                    "unit failed again after re-dispatch — spec gap or factory defect"
                                }
                                _ => "unit already re-dispatched once",
                            };
                            actions.push(action(
                                ActionKind::AlertParent,
                                job,
                                Some(unit.clone()),
                                reason,
                                serde_json::Value::Null,
                            ));
                        } else {
                            // D-5: name the drift exemption in the
                            // reason so the sealed plan receipt
                            // shows why rule 4 did not gate this
                            // re-dispatch.
                            let reset_reason = if class == "verify_reject"
                                && input
                                    .drift_kinds
                                    .iter()
                                    .any(|k| k == "failed_receipt_passed")
                            {
                                "reset failed unit (verify_reject; failed_receipt_passed drift exempted per D-5)"
                            } else {
                                "reset failed unit"
                            };
                            let mut reset = action(
                                ActionKind::ResetUnit,
                                job,
                                Some(unit.clone()),
                                reset_reason,
                                serde_json::Value::Null,
                            );
                            if class == "verify_reject" {
                                if let Some(ev) = input.failed_evidence.get(i) {
                                    reset.evidence = evidence_strings(ev);
                                }
                            }
                            actions.push(reset);
                            actions.push(action(
                                ActionKind::Redispatch,
                                job,
                                Some(unit.clone()),
                                "re-dispatch failed unit",
                                serde_json::Value::Null,
                            ));
                        }
                    }
                    "environment_io" => {
                        actions.push(action(
                            ActionKind::AlertParent,
                            job,
                            Some(unit.clone()),
                            "environment-io failure — overlay path, not re-dispatch",
                            serde_json::Value::Null,
                        ));
                    }
                    "typedness_fail" => {
                        actions.push(action(
                            ActionKind::AlertParent,
                            job,
                            Some(unit.clone()),
                            "typed unit — no auto re-dispatch (typed path gated)",
                            serde_json::Value::Null,
                        ));
                    }
                    "scope_reject" => {
                        actions.push(action(
                            ActionKind::AlertParent,
                            job,
                            Some(unit.clone()),
                            "scope reject — human decides",
                            serde_json::Value::Null,
                        ));
                    }
                    "crate_setup_fail" => {
                        actions.push(action(
                            ActionKind::AlertParent,
                            job,
                            Some(unit.clone()),
                            "crate setup failure — human decides",
                            serde_json::Value::Null,
                        ));
                    }
                    "collect_fail" => {
                        actions.push(action(
                            ActionKind::AlertParent,
                            job,
                            Some(unit.clone()),
                            "collect failure — worktree may be damaged",
                            serde_json::Value::Null,
                        ));
                    }
                    "unknown" => {
                        actions.push(action(
                            ActionKind::AlertParent,
                            job,
                            Some(unit.clone()),
                            "unclassified failure — never re-dispatch unknown",
                            serde_json::Value::Null,
                        ));
                    }
                    _ => {}
                }
            }
        }
    }

    // (7) sweep + verify — only when not gated
    if !gated {
        if !input.orphan_tmp_files.is_empty() {
            actions.push(action(
                ActionKind::SweepTmp,
                job,
                None,
                "sweep dead-pid state.tmp files",
                serde_json::json!({ "files": input.orphan_tmp_files }),
            ));
        }
        for unit in &input.new_receipts {
            if input.failed_units.iter().any(|u| u == unit) {
                continue;
            }
            actions.push(action(
                ActionKind::VerifyReceipt,
                job,
                Some(unit.clone()),
                "new receipt since last scan (D6)",
                serde_json::Value::Null,
            ));
        }
    }

    let executable = input.mode == "armed"
        && !actions.is_empty()
        && !(actions.len() == 1 && actions[0].kind == ActionKind::AlertParent);

    Ok(RepairPlanOutput {
        job: input.job.clone(),
        mode: input.mode.clone(),
        actions,
        alerts,
        executable,
        half_open_probe,
    })
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RepairPlan;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RepairPlanData {
    pub json: String,
}

impl Organelle for RepairPlan {
    fn name(&self) -> &str {
        "repair-plan"
    }
    fn layer(&self) -> Layer {
        Layer::Global
    }
    fn mutation_class(&self) -> MutationClass {
        MutationClass::ReadOnly
    }
    fn inputs(&self) -> Vec<TypeRef> {
        vec![TypeRef::new(Layer::Global, "Text")]
    }
    fn outputs(&self) -> Vec<TypeRef> {
        vec![TypeRef::new(Layer::Global, "RepairPlan")]
    }
    fn execute(&self, inputs: &[TypedValue]) -> Result<Vec<TypedValue>, OrganelleError> {
        let text = inputs
            .get(0)
            .and_then(|v| v.data.as_str())
            .ok_or_else(|| OrganelleError::ExecutionFailed("expected string input".into()))?;
        let parsed: serde_json::Value = serde_json::from_str(text)
            .map_err(|e| OrganelleError::ExecutionFailed(format!("parse input: {}", e)))?;
        let op = parsed
            .get("op")
            .and_then(|v| v.as_str())
            .ok_or_else(|| OrganelleError::ExecutionFailed("missing op".into()))?;

        let out_json = match op {
            "plan" => {
                let input_val = parsed
                    .get("input")
                    .cloned()
                    .ok_or_else(|| OrganelleError::ExecutionFailed("missing input".into()))?;
                let pin: PlannerInput = serde_json::from_value(input_val)
                    .map_err(|e| OrganelleError::ExecutionFailed(format!("parse PlannerInput: {}", e)))?;
                let out = plan(&pin)
                    .map_err(|e| OrganelleError::ExecutionFailed(format!("plan error: {}", e)))?;
                serde_json::to_string(&out)
                    .map_err(|e| OrganelleError::ExecutionFailed(format!("serialize: {}", e)))?
            }
            "backoff" => {
                let r = parsed
                    .get("repairs_24h")
                    .and_then(|v| v.as_i64())
                    .ok_or_else(|| OrganelleError::ExecutionFailed("missing repairs_24h".into()))?;
                serde_json::json!({ "backoff_secs": backoff_secs(r) }).to_string()
            }
            "backoff_remaining" => {
                let r = parsed
                    .get("repairs_24h")
                    .and_then(|v| v.as_i64())
                    .ok_or_else(|| OrganelleError::ExecutionFailed("missing repairs_24h".into()))?;
                let last = parsed.get("last_repair_ts").and_then(|v| v.as_i64());
                let now = parsed
                    .get("now_unix")
                    .and_then(|v| v.as_i64())
                    .ok_or_else(|| OrganelleError::ExecutionFailed("missing now_unix".into()))?;
                serde_json::json!({ "backoff_remaining_secs": backoff_remaining_secs(r, last, now) })
                    .to_string()
            }
            other => {
                return Err(OrganelleError::ExecutionFailed(format!(
                    "unknown op {:?}",
                    other
                )))
            }
        };

        Ok(vec![TypedValue::new(
            TypeRef::new(Layer::Global, "RepairPlan"),
            serde_json::json!(out_json),
        )])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base_input() -> PlannerInput {
        PlannerInput {
            job: "j1".to_string(),
            mode: "dry-run".to_string(),
            scheduler_alive: true,
            scheduler_cpu_delta: Some(500),
            state_mtime_age_secs: 10,
            receipt_mtime_age_secs: 10,
            drift_kinds: vec![],
            failed_units: vec![],
            failed_classes: vec![],
            failed_evidence: vec![],
            probe_verdict: "green".to_string(),
            scheduler_kills_24h: 0,
            repairs_24h: 0,
            redispatches_for_unit: vec![],
            stuck_secs: 1800,
            has_non_terminal: false,
            scheduler_count: 1,
            last_repair_ts: None,
            now_unix: 1000000,
            orphan_tmp_files: vec![],
            startup_death: false,
            startup_deaths_24h: 0,
            new_receipts: vec![],
        }
    }

    fn dead_scheduler_input() -> PlannerInput {
        let mut i = base_input();
        i.scheduler_alive = false;
        i.has_non_terminal = true;
        i.drift_kinds = vec!["running_with_receipt".to_string()];
        i
    }

    #[test]
    fn healthy_plan_empty() {
        let out = plan(&base_input()).unwrap();
        assert!(out.actions.is_empty());
        assert!(!out.executable);
        assert!(!out.half_open_probe);
    }

    #[test]
    fn budget_gate_fires_first() {
        let mut i = dead_scheduler_input();
        i.repairs_24h = 3;
        i.last_repair_ts = Some(999999);
        let out = plan(&i).unwrap();
        assert_eq!(out.actions.len(), 1);
        assert_eq!(out.actions[0].kind, ActionKind::AlertParent);
        assert!(out.actions[0].reason.contains("repair budget exhausted"));
        assert!(out.alerts.contains(&"budget".to_string()));
        assert!(!out.executable);
        assert!(!out.half_open_probe);
    }

    #[test]
    fn overlay_red_blocks_everything() {
        let mut i = dead_scheduler_input();
        i.probe_verdict = "red_edquot".to_string();
        i.failed_units = vec!["u1".to_string()];
        i.failed_classes = vec!["test_fail".to_string()];
        let out = plan(&i).unwrap();
        let kinds: Vec<ActionKind> = out.actions.iter().map(|a| a.kind).collect();
        assert_eq!(
            kinds,
            vec![
                ActionKind::FreeTargets,
                ActionKind::SwitchTargetDir,
                ActionKind::WaitGreenWindow
            ]
        );
    }

    #[test]
    fn dead_scheduler_reconcile_relaunch() {
        let out = plan(&dead_scheduler_input()).unwrap();
        let kinds: Vec<ActionKind> = out.actions.iter().map(|a| a.kind).collect();
        assert_eq!(kinds, vec![ActionKind::Reconcile, ActionKind::Relaunch]);
    }

    #[test]
    fn drift_under_live_scheduler_alerts_only() {
        let mut i = base_input();
        i.drift_kinds = vec!["running_with_receipt".to_string()];
        let out = plan(&i).unwrap();
        assert_eq!(out.actions.len(), 1);
        assert_eq!(out.actions[0].kind, ActionKind::AlertParent);
        assert!(out.actions.iter().all(|a| a.kind != ActionKind::Reconcile));
    }

    #[test]
    fn stuck_job_alerts_no_kill() {
        let mut i = base_input();
        i.state_mtime_age_secs = 2000;
        i.receipt_mtime_age_secs = 2000;
        i.scheduler_cpu_delta = Some(0);
        let out = plan(&i).unwrap();
        assert_eq!(out.actions.len(), 1);
        assert_eq!(out.actions[0].kind, ActionKind::AlertParent);
        assert!(out.actions[0].reason.to_lowercase().contains("stuck"));
        // No kill kind exists; ensure no invented kind.
        for a in &out.actions {
            assert!(matches!(
                a.kind,
                ActionKind::AlertParent
                    | ActionKind::Reconcile
                    | ActionKind::ResetUnit
                    | ActionKind::Relaunch
                    | ActionKind::FreeTargets
                    | ActionKind::SwitchTargetDir
                    | ActionKind::WaitGreenWindow
                    | ActionKind::VerifyReceipt
                    | ActionKind::Redispatch
                    | ActionKind::SweepTmp
            ));
        }
    }

    #[test]
    fn verify_reject_redispatches_with_evidence() {
        // D-4(f): a verify_reject plans [ResetUnit, Redispatch]
        // exactly like test_fail, with the verifier's reasons
        // attached verbatim to the ResetUnit action.
        let mut i = base_input();
        i.failed_units = vec!["u1".to_string()];
        i.failed_classes = vec!["verify_reject".to_string()];
        i.failed_evidence = vec![serde_json::json!({
            "receipt_sha": "abc123",
            "reasons": "tier1_detail: test result: FAILED | tier2_verdict: REJECT tier2_detail: SIGNATURE_INVALID",
            "ts": 999,
        })];
        let out = plan(&i).unwrap();
        let kinds: Vec<ActionKind> = out.actions.iter().map(|a| a.kind).collect();
        assert_eq!(kinds, vec![ActionKind::ResetUnit, ActionKind::Redispatch]);
        assert_eq!(out.actions[0].unit.as_deref(), Some("u1"));
        assert_eq!(out.actions[0].evidence.len(), 1);
        assert!(
            out.actions[0].evidence[0].contains("SIGNATURE_INVALID"),
            "evidence must carry the verifier reasons verbatim: {:?}",
            out.actions[0].evidence
        );
    }

    #[test]
    fn verify_reject_second_time_alerts() {
        // D-4(f): a verify_reject that fails again alerts with
        // the 'failed again' reason, never a second re-dispatch.
        let mut i = base_input();
        i.failed_units = vec!["u1".to_string()];
        i.failed_classes = vec!["verify_reject".to_string()];
        i.failed_evidence = vec![serde_json::json!({
            "receipt_sha": "abc123",
            "reasons": "SIGNATURE_INVALID",
            "ts": 999,
        })];
        i.redispatches_for_unit = vec!["u1".to_string()];
        let out = plan(&i).unwrap();
        assert_eq!(out.actions.len(), 1);
        assert_eq!(out.actions[0].kind, ActionKind::AlertParent);
        assert!(out.actions[0].reason.contains("failed again"));
        assert!(out.actions.iter().all(|a| a.kind != ActionKind::Redispatch));
    }

    #[test]
    fn verify_reject_redispatches_despite_drift() {
        // D-5 REGRESSION (the gap Lane B missed): the full reject
        // loop WITH the drift present. A verify_reject unit is
        // failed while its receipt still claims pass, so
        // `failed_receipt_passed` drift ALWAYS accompanies it.
        // Pre-fix, rule 4 fired first and the plan was
        // [AlertParent] — the redispatch was unreachable. The
        // exemption lets rule 6 run: [ResetUnit, Redispatch]
        // with the verifier reasons verbatim on the ResetUnit.
        let mut i = base_input();
        i.drift_kinds = vec!["failed_receipt_passed".to_string()];
        i.failed_units = vec!["u1".to_string()];
        i.failed_classes = vec!["verify_reject".to_string()];
        i.failed_evidence = vec![serde_json::json!({
            "receipt_sha": "abc123",
            "reasons": "tier1_detail: test result: FAILED | tier2_verdict: REJECT tier2_detail: SIGNATURE_INVALID",
            "ts": 999,
        })];
        let out = plan(&i).unwrap();
        let kinds: Vec<ActionKind> = out.actions.iter().map(|a| a.kind).collect();
        assert_eq!(
            kinds,
            vec![ActionKind::ResetUnit, ActionKind::Redispatch],
            "D-5: drift must not gate a verify_reject re-dispatch"
        );
        assert_eq!(out.actions[0].unit.as_deref(), Some("u1"));
        assert_eq!(out.actions[0].evidence.len(), 1);
        assert!(
            out.actions[0].evidence[0].contains("SIGNATURE_INVALID"),
            "evidence must carry the verifier reasons verbatim: {:?}",
            out.actions[0].evidence
        );
        assert!(
            out.actions[0].reason.contains("D-5"),
            "reset reason must name the drift exemption: {}",
            out.actions[0].reason
        );
    }

    #[test]
    fn failed_receipt_passed_without_reject_still_alerts() {
        // D-5 targeting guard: the exemption fires ONLY for units
        // with a live verify_reject record. The same drift kind
        // on a unit with NO reject record (here: a test_fail unit
        // whose receipt claims pass — genuine drift) still gates
        // on rule 4.
        let mut i = base_input();
        i.drift_kinds = vec!["failed_receipt_passed".to_string()];
        i.failed_units = vec!["u1".to_string()];
        i.failed_classes = vec!["test_fail".to_string()];
        let out = plan(&i).unwrap();
        assert_eq!(out.actions.len(), 1);
        assert_eq!(out.actions[0].kind, ActionKind::AlertParent);
        assert!(out.actions[0].reason.contains("drift under live scheduler"));
        assert!(out.actions.iter().all(|a| a.kind != ActionKind::Redispatch));
    }

    #[test]
    fn unrelated_drift_still_gates_despite_reject() {
        // D-5 targeting guard: when a verify_reject unit exists
        // AND an unrelated drift kind is present, the unrelated
        // drift still gates on rule 4 — the exemption covers only
        // `failed_receipt_passed`, never other kinds.
        let mut i = base_input();
        i.drift_kinds = vec![
            "failed_receipt_passed".to_string(),
            "running_with_receipt".to_string(),
        ];
        i.failed_units = vec!["u1".to_string()];
        i.failed_classes = vec!["verify_reject".to_string()];
        i.failed_evidence = vec![serde_json::json!({
            "receipt_sha": "abc123",
            "reasons": "SIGNATURE_INVALID",
            "ts": 999,
        })];
        let out = plan(&i).unwrap();
        assert_eq!(out.actions.len(), 1);
        assert_eq!(out.actions[0].kind, ActionKind::AlertParent);
        assert!(out.actions[0].reason.contains("drift under live scheduler"));
        assert!(out.actions.iter().all(|a| a.kind != ActionKind::Redispatch));
    }

    #[test]
    fn testfail_redispatch_once() {
        let mut i = base_input();
        i.failed_units = vec!["u2".to_string()];
        i.failed_classes = vec!["test_fail".to_string()];
        let out = plan(&i).unwrap();
        let kinds: Vec<ActionKind> = out.actions.iter().map(|a| a.kind).collect();
        assert_eq!(kinds, vec![ActionKind::ResetUnit, ActionKind::Redispatch]);
        assert_eq!(out.actions[0].unit.as_deref(), Some("u2"));
        assert_eq!(out.actions[1].unit.as_deref(), Some("u2"));
    }

    #[test]
    fn testfail_second_time_alerts() {
        let mut i = base_input();
        i.failed_units = vec!["u2".to_string()];
        i.failed_classes = vec!["test_fail".to_string()];
        i.redispatches_for_unit = vec!["u2".to_string()];
        let out = plan(&i).unwrap();
        assert_eq!(out.actions.len(), 1);
        assert_eq!(out.actions[0].kind, ActionKind::AlertParent);
        assert!(out.actions.iter().all(|a| a.kind != ActionKind::Redispatch));
    }

    #[test]
    fn typedness_never_redispatches() {
        let mut i = base_input();
        i.failed_units = vec!["u2".to_string()];
        i.failed_classes = vec!["typedness_fail".to_string()];
        let out = plan(&i).unwrap();
        assert_eq!(out.actions.len(), 1);
        assert_eq!(out.actions[0].kind, ActionKind::AlertParent);
        assert!(out.actions.iter().all(|a| a.kind != ActionKind::Redispatch));
    }

    #[test]
    fn unknown_never_redispatches() {
        let mut i = base_input();
        i.failed_units = vec!["u2".to_string()];
        i.failed_classes = vec!["unknown".to_string()];
        let out = plan(&i).unwrap();
        assert_eq!(out.actions.len(), 1);
        assert_eq!(out.actions[0].kind, ActionKind::AlertParent);
        assert!(out.actions.iter().all(|a| a.kind != ActionKind::Redispatch));
    }

    #[test]
    fn environment_io_with_green_probe_alerts() {
        let mut i = base_input();
        i.failed_units = vec!["u2".to_string()];
        i.failed_classes = vec!["environment_io".to_string()];
        let out = plan(&i).unwrap();
        assert_eq!(out.actions.len(), 1);
        assert_eq!(out.actions[0].kind, ActionKind::AlertParent);
        assert!(out.actions.iter().all(|a| a.kind != ActionKind::Redispatch));
    }

    #[test]
    fn executable_only_when_armed() {
        let i = dead_scheduler_input();
        let out = plan(&i).unwrap();
        assert!(!out.executable);
        let mut i2 = i.clone();
        i2.mode = "armed".to_string();
        let out2 = plan(&i2).unwrap();
        assert!(out2.executable);
    }

    #[test]
    fn backoff_grows() {
        assert_eq!(backoff_secs(0), 300);
        assert_eq!(backoff_secs(1), 900);
        assert_eq!(backoff_secs(2), 2700);
        assert_eq!(backoff_secs(3), -1);
    }

    #[test]
    fn validation_errors() {
        let mut i = base_input();
        i.mode = "yolo".to_string();
        assert!(matches!(plan(&i), Err(PlannerError::UnknownMode(_))));

        let mut i = base_input();
        i.probe_verdict = "purple".to_string();
        assert!(matches!(plan(&i), Err(PlannerError::UnknownProbe(_))));

        let mut i = base_input();
        i.failed_units = vec!["u1".to_string()];
        i.failed_classes = vec!["weird".to_string()];
        assert!(matches!(plan(&i), Err(PlannerError::UnknownClass(_))));

        let mut i = base_input();
        i.failed_units = vec!["u1".to_string()];
        i.failed_classes = vec![];
        assert!(matches!(plan(&i), Err(PlannerError::LengthMismatch)));
    }

    #[test]
    fn backoff_enforced_against_timestamp() {
        let mut i = dead_scheduler_input();
        i.repairs_24h = 1;
        i.last_repair_ts = Some(999900);
        i.now_unix = 1000000;
        let out = plan(&i).unwrap();
        assert_eq!(out.actions.len(), 1);
        assert_eq!(out.actions[0].kind, ActionKind::AlertParent);
        assert!(out.actions[0].reason.contains("backoff"));
        assert!(out.alerts.contains(&"backoff".to_string()));
        assert!(!out.executable);

        let mut i2 = i.clone();
        i2.last_repair_ts = Some(999600);
        let out2 = plan(&i2).unwrap();
        let kinds: Vec<ActionKind> = out2.actions.iter().map(|a| a.kind).collect();
        assert_eq!(kinds, vec![ActionKind::Reconcile, ActionKind::Relaunch]);
    }

    #[test]
    fn backoff_second_step_uses_900() {
        let mut i = dead_scheduler_input();
        i.repairs_24h = 2;
        i.last_repair_ts = Some(999200);
        i.now_unix = 1000000;
        let out = plan(&i).unwrap();
        assert_eq!(out.actions.len(), 1);
        assert_eq!(out.actions[0].kind, ActionKind::AlertParent);
        assert!(out.actions[0].reason.contains("backoff"));

        let mut i2 = i.clone();
        i2.last_repair_ts = Some(999000);
        let out2 = plan(&i2).unwrap();
        let kinds: Vec<ActionKind> = out2.actions.iter().map(|a| a.kind).collect();
        assert_eq!(kinds, vec![ActionKind::Reconcile, ActionKind::Relaunch]);
    }

    #[test]
    fn backoff_none_timestamp_skips_gate() {
        let mut i = dead_scheduler_input();
        i.repairs_24h = 1;
        i.last_repair_ts = None;
        let out = plan(&i).unwrap();
        let kinds: Vec<ActionKind> = out.actions.iter().map(|a| a.kind).collect();
        assert_eq!(kinds, vec![ActionKind::Reconcile, ActionKind::Relaunch]);
        assert!(out.actions.iter().all(|a| !a.reason.contains("backoff")));
    }

    #[test]
    fn backoff_remaining_values() {
        assert_eq!(backoff_remaining_secs(0, None, 1000000), 0);
        assert_eq!(backoff_remaining_secs(1, Some(999900), 1000000), 200);
        assert_eq!(backoff_remaining_secs(1, Some(999000), 1000000), 0);
        assert_eq!(backoff_remaining_secs(3, Some(999900), 1000000), -1);
    }

    #[test]
    fn half_open_probe_after_cooldown() {
        let mut i = dead_scheduler_input();
        i.repairs_24h = 3;
        i.last_repair_ts = Some(978400);
        i.now_unix = 1000000;
        let out = plan(&i).unwrap();
        let kinds: Vec<ActionKind> = out.actions.iter().map(|a| a.kind).collect();
        assert_eq!(kinds, vec![ActionKind::Reconcile, ActionKind::Relaunch]);
        assert!(out.half_open_probe);
    }

    #[test]
    fn half_open_still_gated_before_cooldown() {
        let mut i = dead_scheduler_input();
        i.repairs_24h = 3;
        i.last_repair_ts = Some(990000);
        i.now_unix = 1000000;
        let out = plan(&i).unwrap();
        assert_eq!(out.actions.len(), 1);
        assert_eq!(out.actions[0].kind, ActionKind::AlertParent);
        assert!(out.actions[0].reason.contains("repair budget exhausted"));
        assert!(!out.half_open_probe);
        assert!(out.actions.iter().all(|a| a.kind != ActionKind::Reconcile));
    }

    #[test]
    fn scheduler_cap_defers_relaunch() {
        let mut i = dead_scheduler_input();
        i.scheduler_count = 3;
        let out = plan(&i).unwrap();
        let kinds: Vec<ActionKind> = out.actions.iter().map(|a| a.kind).collect();
        assert_eq!(kinds, vec![ActionKind::Reconcile, ActionKind::AlertParent]);
        assert!(out.actions[1].reason.to_lowercase().contains("cap"));

        let mut i2 = dead_scheduler_input();
        i2.scheduler_count = 2;
        let out2 = plan(&i2).unwrap();
        let kinds2: Vec<ActionKind> = out2.actions.iter().map(|a| a.kind).collect();
        assert_eq!(kinds2, vec![ActionKind::Reconcile, ActionKind::Relaunch]);
    }

    #[test]
    fn startup_death_separate_budget() {
        let mut i = dead_scheduler_input();
        i.startup_death = true;
        i.startup_deaths_24h = 3;
        let out = plan(&i).unwrap();
        assert_eq!(out.actions.len(), 1);
        assert_eq!(out.actions[0].kind, ActionKind::AlertParent);
        assert!(out.actions[0].reason.to_lowercase().contains("startup"));
        assert!(out.alerts.contains(&"startup-budget".to_string()));

        let mut i2 = dead_scheduler_input();
        i2.startup_death = true;
        i2.startup_deaths_24h = 2;
        let out2 = plan(&i2).unwrap();
        let kinds: Vec<ActionKind> = out2.actions.iter().map(|a| a.kind).collect();
        assert_eq!(kinds, vec![ActionKind::Reconcile, ActionKind::Relaunch]);
        assert!(out2.actions[1].reason.to_lowercase().contains("startup"));
    }

    #[test]
    fn sweep_tmp_appended_to_healthy() {
        let mut i = base_input();
        i.orphan_tmp_files = vec!["state.tmp-123".to_string()];
        let out = plan(&i).unwrap();
        assert_eq!(out.actions.len(), 1);
        assert_eq!(out.actions[0].kind, ActionKind::SweepTmp);
        assert_eq!(
            out.actions[0].params.get("files").unwrap(),
            &serde_json::json!(["state.tmp-123"])
        );
        assert!(!out.executable);

        let mut i2 = i.clone();
        i2.mode = "armed".to_string();
        let out2 = plan(&i2).unwrap();
        assert!(out2.executable);
    }

    #[test]
    fn sweep_tmp_blocked_by_budget_gate() {
        let mut i = base_input();
        i.repairs_24h = 3;
        i.last_repair_ts = Some(999999);
        i.orphan_tmp_files = vec!["state.tmp-123".to_string()];
        let out = plan(&i).unwrap();
        assert_eq!(out.actions.len(), 1);
        assert_eq!(out.actions[0].kind, ActionKind::AlertParent);
        assert!(out.actions.iter().all(|a| a.kind != ActionKind::SweepTmp));
    }

    #[test]
    fn new_receipt_verifies() {
        let mut i = base_input();
        i.new_receipts = vec!["u2".to_string()];
        let out = plan(&i).unwrap();
        assert_eq!(out.actions.len(), 1);
        assert_eq!(out.actions[0].kind, ActionKind::VerifyReceipt);
        assert_eq!(out.actions[0].unit.as_deref(), Some("u2"));

        let mut i2 = base_input();
        i2.new_receipts = vec!["u2".to_string()];
        i2.failed_units = vec!["u2".to_string()];
        i2.failed_classes = vec!["test_fail".to_string()];
        let out2 = plan(&i2).unwrap();
        assert!(out2.actions.iter().all(|a| a.kind != ActionKind::VerifyReceipt));
        let kinds: Vec<ActionKind> = out2.actions.iter().map(|a| a.kind).collect();
        assert_eq!(kinds, vec![ActionKind::ResetUnit, ActionKind::Redispatch]);
    }

    #[test]
    fn free_targets_params_carry_cap() {
        let mut i = base_input();
        i.probe_verdict = "red_edquot".to_string();
        let out = plan(&i).unwrap();
        assert_eq!(out.actions[0].kind, ActionKind::FreeTargets);
        assert_eq!(
            out.actions[0].params.get("max_bytes").unwrap(),
            &serde_json::json!(524288000u64)
        );
        assert_eq!(out.actions[1].kind, ActionKind::SwitchTargetDir);
        assert!(out.actions[1].params.is_null());
        assert_eq!(out.actions[2].kind, ActionKind::WaitGreenWindow);
        assert!(out.actions[2].params.is_null());
    }

    #[test]
    fn membrane_smoke() {
        let o = RepairPlan;
        assert_eq!(o.name(), "repair-plan");
        assert!(matches!(o.layer(), Layer::Global));
        assert!(matches!(o.mutation_class(), MutationClass::ReadOnly));
        assert_eq!(o.inputs().len(), 1);
        assert_eq!(o.inputs()[0].name, "Text");
        assert_eq!(o.outputs().len(), 1);
        assert_eq!(o.outputs()[0].name, "RepairPlan");

        let input = serde_json::json!({
            "op": "plan",
            "input": serde_json::to_value(base_input()).unwrap()
        })
        .to_string();
        let tv = TypedValue::new(
            TypeRef::new(Layer::Global, "Text"),
            serde_json::json!(input),
        );
        let out = o.execute(&[tv]).unwrap();
        assert_eq!(out.len(), 1);
        let s = out[0].data.as_str().unwrap();
        let parsed: serde_json::Value = serde_json::from_str(s).unwrap();
        assert_eq!(parsed["actions"].as_array().unwrap().len(), 0);
    }
}