use organelle_core::{Layer, MutationClass, Organelle, OrganelleError, TypeRef, TypedValue};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum UnitStatus {
    Pending,
    Running,
    Done,
    Failed,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UnitRow {
    pub id: String,
    pub status: UnitStatus,
    pub worktree: Option<String>,
    pub receipt_path: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReceiptInfo {
    pub exists: bool,
    pub test_pass: Option<bool>,
    pub valence: Option<String>,
    pub mtime_unix: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UnitSnapshot {
    pub id: String,
    pub status: UnitStatus,
    pub worktree: Option<String>,
    pub receipt_path: Option<String>,
    pub receipt: ReceiptInfo,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Drift {
    pub unit_id: String,
    pub kind: String,
    pub detail: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JobSnapshot {
    pub job: String,
    pub units: Vec<UnitSnapshot>,
    pub drifts: Vec<Drift>,
    pub state_mtime_unix: i64,
    pub all_done: bool,
    pub any_failed: bool,
    pub has_pending: bool,
    pub has_running: bool,
    pub orphan_tmp_files: Vec<String>,
}

#[derive(Debug, thiserror::Error)]
pub enum JobStateError {
    #[error("state file missing: {0}")]
    MissingState(String),
    #[error("state file invalid: {0}")]
    InvalidState(String),
    #[error("receipt file invalid: {0}: {1}")]
    InvalidReceipt(String, String),
    #[error("io error: {0}")]
    Io(String),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JobStateData {
    pub json: String,
}

fn mtime_unix(path: &Path) -> Option<i64> {
    let meta = fs::metadata(path).ok()?;
    let modified = meta.modified().ok()?;
    let dur = modified.duration_since(UNIX_EPOCH).ok()?;
    Some(dur.as_secs() as i64)
}

fn parse_state(raw: &str) -> Result<Vec<UnitRow>, JobStateError> {
    let value: serde_json::Value = serde_json::from_str(raw)
        .map_err(|e| JobStateError::InvalidState(format!("parse error: {}", e)))?;
    let obj = value
        .as_object()
        .ok_or_else(|| JobStateError::InvalidState("top-level not an object".to_string()))?;
    let units_val = obj
        .get("units")
        .ok_or_else(|| JobStateError::InvalidState("missing 'units' key".to_string()))?;
    let units_arr = units_val
        .as_array()
        .ok_or_else(|| JobStateError::InvalidState("'units' is not an array".to_string()))?;
    let mut out = Vec::with_capacity(units_arr.len());
    for (idx, u) in units_arr.iter().enumerate() {
        let uobj = u
            .as_object()
            .ok_or_else(|| JobStateError::InvalidState(format!("unit {} not an object", idx)))?;
        let id_val = uobj
            .get("id")
            .ok_or_else(|| JobStateError::InvalidState(format!("unit {} missing 'id'", idx)))?;
        let id = id_val
            .as_str()
            .ok_or_else(|| JobStateError::InvalidState(format!("unit {} 'id' not a string", idx)))?
            .to_string();
        let status_val = uobj
            .get("status")
            .ok_or_else(|| JobStateError::InvalidState(format!("unit {} missing 'status'", idx)))?;
        let status_str = status_val
            .as_str()
            .ok_or_else(|| {
                JobStateError::InvalidState(format!("unit {} 'status' not a string", idx))
            })?;
        let status = match status_str {
            "pending" => UnitStatus::Pending,
            "running" => UnitStatus::Running,
            "done" => UnitStatus::Done,
            "failed" => UnitStatus::Failed,
            other => {
                return Err(JobStateError::InvalidState(format!(
                    "unit {} unknown status '{}'",
                    idx, other
                )))
            }
        };
        let worktree = match uobj.get("worktree") {
            Some(serde_json::Value::String(s)) => Some(s.clone()),
            Some(serde_json::Value::Null) | None => None,
            Some(_) => {
                return Err(JobStateError::InvalidState(format!(
                    "unit {} 'worktree' not a string",
                    idx
                )))
            }
        };
        let receipt_path = match uobj.get("receipt_path") {
            Some(serde_json::Value::String(s)) => Some(s.clone()),
            Some(serde_json::Value::Null) | None => None,
            Some(_) => {
                return Err(JobStateError::InvalidState(format!(
                    "unit {} 'receipt_path' not a string",
                    idx
                )))
            }
        };
        out.push(UnitRow {
            id,
            status,
            worktree,
            receipt_path,
        });
    }
    Ok(out)
}

fn read_receipt(path: &Path) -> Result<ReceiptInfo, JobStateError> {
    if !path.exists() {
        return Ok(ReceiptInfo {
            exists: false,
            test_pass: None,
            valence: None,
            mtime_unix: None,
        });
    }
    let raw = fs::read_to_string(path)
        .map_err(|e| JobStateError::Io(format!("{}: {}", path.display(), e)))?;
    let value: serde_json::Value = serde_json::from_str(&raw).map_err(|e| {
        JobStateError::InvalidReceipt(path.display().to_string(), e.to_string())
    })?;
    let obj = value.as_object().ok_or_else(|| {
        JobStateError::InvalidReceipt(
            path.display().to_string(),
            "receipt not a JSON object".to_string(),
        )
    })?;
    let test_pass = match obj.get("test_pass") {
        Some(serde_json::Value::Bool(b)) => Some(*b),
        Some(serde_json::Value::Null) | None => None,
        Some(_) => {
            return Err(JobStateError::InvalidReceipt(
                path.display().to_string(),
                "'test_pass' not a bool".to_string(),
            ))
        }
    };
    let valence = match obj.get("valence") {
        Some(serde_json::Value::String(s)) => Some(s.clone()),
        Some(serde_json::Value::Null) | None => None,
        Some(_) => {
            return Err(JobStateError::InvalidReceipt(
                path.display().to_string(),
                "'valence' not a string".to_string(),
            ))
        }
    };
    let mtime = mtime_unix(path);
    Ok(ReceiptInfo {
        exists: true,
        test_pass,
        valence,
        mtime_unix: mtime,
    })
}

pub fn snapshot(job_dir: &str) -> Result<JobSnapshot, JobStateError> {
    let dir = Path::new(job_dir);
    let job = dir
        .file_name()
        .and_then(|s| s.to_str())
        .map(|s| s.to_string())
        .unwrap_or_else(|| job_dir.to_string());

    let state_path = dir.join("state.json");
    if !state_path.exists() {
        return Err(JobStateError::MissingState(state_path.display().to_string()));
    }
    let state_raw = fs::read_to_string(&state_path)
        .map_err(|e| JobStateError::Io(format!("{}: {}", state_path.display(), e)))?;
    let rows = parse_state(&state_raw)?;
    let state_mtime = mtime_unix(&state_path).unwrap_or(0);

    let mut drifts: Vec<Drift> = Vec::new();
    let mut snapshots: Vec<UnitSnapshot> = Vec::with_capacity(rows.len());

    for row in &rows {
        let receipt_path_str = match &row.receipt_path {
            Some(p) => p.clone(),
            None => dir
                .join("receipts")
                .join("units")
                .join(format!("{}.receipt.json", row.id))
                .to_string_lossy()
                .to_string(),
        };
        let receipt_path = PathBuf::from(&receipt_path_str);
        let receipt = read_receipt(&receipt_path)?;

        match row.status {
            UnitStatus::Running if receipt.exists => drifts.push(Drift {
                unit_id: row.id.clone(),
                kind: "running_with_receipt".to_string(),
                detail: format!("unit {} is running but receipt exists", row.id),
            }),
            UnitStatus::Pending if receipt.exists => drifts.push(Drift {
                unit_id: row.id.clone(),
                kind: "pending_with_receipt".to_string(),
                detail: format!("unit {} is pending but receipt exists", row.id),
            }),
            UnitStatus::Done if !receipt.exists => drifts.push(Drift {
                unit_id: row.id.clone(),
                kind: "done_without_receipt".to_string(),
                detail: format!("unit {} is done but receipt missing", row.id),
            }),
            UnitStatus::Done if receipt.test_pass == Some(false) => drifts.push(Drift {
                unit_id: row.id.clone(),
                kind: "done_receipt_failed".to_string(),
                detail: format!("unit {} is done but receipt test_pass is false", row.id),
            }),
            UnitStatus::Failed if receipt.test_pass == Some(true) => drifts.push(Drift {
                unit_id: row.id.clone(),
                kind: "failed_receipt_passed".to_string(),
                detail: format!("unit {} is failed but receipt test_pass is true", row.id),
            }),
            _ => {}
        }

        snapshots.push(UnitSnapshot {
            id: row.id.clone(),
            status: row.status,
            worktree: row.worktree.clone(),
            receipt_path: Some(receipt_path_str),
            receipt,
        });
    }

    let mut orphan_tmp_files: Vec<String> = Vec::new();
    if let Ok(entries) = fs::read_dir(dir) {
        for entry in entries.flatten() {
            if let Some(name) = entry.file_name().to_str() {
                if name.starts_with("state.tmp-") {
                    orphan_tmp_files.push(name.to_string());
                }
            }
        }
    }
    orphan_tmp_files.sort();

    let all_done = !rows.is_empty() && rows.iter().all(|r| r.status == UnitStatus::Done);
    let any_failed = rows.iter().any(|r| r.status == UnitStatus::Failed);
    let has_pending = rows.iter().any(|r| r.status == UnitStatus::Pending);
    let has_running = rows.iter().any(|r| r.status == UnitStatus::Running);

    snapshots.sort_by(|a, b| a.id.cmp(&b.id));

    Ok(JobSnapshot {
        job,
        units: snapshots,
        drifts,
        state_mtime_unix: state_mtime,
        all_done,
        any_failed,
        has_pending,
        has_running,
        orphan_tmp_files,
    })
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JobState;

impl Organelle for JobState {
    fn name(&self) -> &str {
        "job-state"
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
        vec![TypeRef::new(Layer::Global, "JobState")]
    }
    fn execute(&self, inputs: &[TypedValue]) -> Result<Vec<TypedValue>, OrganelleError> {
        let input = inputs
            .first()
            .ok_or_else(|| OrganelleError::ExecutionFailed("missing input".to_string()))?;
        let text = input
            .data
            .as_str()
            .ok_or_else(|| OrganelleError::ExecutionFailed("expected string".to_string()))?;
        let parsed: serde_json::Value = serde_json::from_str(text)
            .map_err(|e| OrganelleError::ExecutionFailed(format!("invalid input json: {}", e)))?;
        let obj = parsed
            .as_object()
            .ok_or_else(|| OrganelleError::ExecutionFailed("input not an object".to_string()))?;
        let op = obj
            .get("op")
            .and_then(|v| v.as_str())
            .ok_or_else(|| OrganelleError::ExecutionFailed("missing 'op'".to_string()))?;
        match op {
            "snapshot" => {
                let job_dir = obj
                    .get("job_dir")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| {
                        OrganelleError::ExecutionFailed("missing 'job_dir'".to_string())
                    })?;
                let snap = snapshot(job_dir)
                    .map_err(|e| OrganelleError::ExecutionFailed(e.to_string()))?;
                let json = serde_json::to_string(&snap)
                    .map_err(|e| OrganelleError::ExecutionFailed(e.to_string()))?;
                let data = JobStateData { json };
                let out_val = serde_json::to_value(&data)
                    .map_err(|e| OrganelleError::ExecutionFailed(e.to_string()))?;
                Ok(vec![TypedValue::new(
                    TypeRef::new(Layer::Global, "JobState"),
                    out_val,
                )])
            }
            other => Err(OrganelleError::ExecutionFailed(format!(
                "unknown op '{}'",
                other
            ))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static COUNTER: AtomicU64 = AtomicU64::new(0);

    fn unique_dir(test_name: &str) -> PathBuf {
        let pid = std::process::id();
        let nanos = std::time::SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let c = COUNTER.fetch_add(1, Ordering::SeqCst);
        let name = format!("remediator_{}_{}_{}_{}", test_name, pid, nanos, c);
        let dir = std::env::temp_dir().join(name);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write_state(dir: &Path, units: serde_json::Value) {
        let state = serde_json::json!({ "units": units });
        fs::write(dir.join("state.json"), serde_json::to_string(&state).unwrap()).unwrap();
    }

    fn write_receipt(dir: &Path, id: &str, content: &str) {
        let rdir = dir.join("receipts").join("units");
        fs::create_dir_all(&rdir).unwrap();
        fs::write(rdir.join(format!("{}.receipt.json", id)), content).unwrap();
    }

    #[test]
    fn state_parses_all_statuses() {
        let dir = unique_dir("state_parses_all_statuses");
        let units = serde_json::json!([
            {"id":"a","status":"pending","worktree":"/wt/a","receipt_path":"/r/a.json"},
            {"id":"b","status":"running","worktree":"/wt/b","receipt_path":"/r/b.json"},
            {"id":"c","status":"done","worktree":"/wt/c","receipt_path":"/r/c.json"},
            {"id":"d","status":"failed","worktree":"/wt/d","receipt_path":"/r/d.json"}
        ]);
        write_state(&dir, units);
        let snap = snapshot(dir.to_str().unwrap()).unwrap();
        assert_eq!(snap.units.len(), 4);
        let a = snap.units.iter().find(|u| u.id == "a").unwrap();
        assert_eq!(a.status, UnitStatus::Pending);
        assert_eq!(a.worktree.as_deref(), Some("/wt/a"));
        assert_eq!(a.receipt_path.as_deref(), Some("/r/a.json"));
        let d = snap.units.iter().find(|u| u.id == "d").unwrap();
        assert_eq!(d.status, UnitStatus::Failed);
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn receipt_presence_detected() {
        let dir = unique_dir("receipt_presence_detected");
        let units = serde_json::json!([
            {"id":"u1","status":"done"},
            {"id":"u2","status":"done"}
        ]);
        write_state(&dir, units);
        write_receipt(&dir, "u1", r#"{"test_pass":true,"valence":"Positive"}"#);
        let snap = snapshot(dir.to_str().unwrap()).unwrap();
        let u1 = snap.units.iter().find(|u| u.id == "u1").unwrap();
        assert!(u1.receipt.exists);
        assert_eq!(u1.receipt.test_pass, Some(true));
        assert_eq!(u1.receipt.valence.as_deref(), Some("Positive"));
        assert!(u1.receipt.mtime_unix.is_some());
        let u2 = snap.units.iter().find(|u| u.id == "u2").unwrap();
        assert!(!u2.receipt.exists);
        assert_eq!(u2.receipt.test_pass, None);
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn drift_running_with_receipt() {
        let dir = unique_dir("drift_running_with_receipt");
        write_state(&dir, serde_json::json!([{"id":"u1","status":"running"}]));
        write_receipt(&dir, "u1", r#"{"test_pass":true}"#);
        let snap = snapshot(dir.to_str().unwrap()).unwrap();
        assert_eq!(snap.drifts.len(), 1);
        assert_eq!(snap.drifts[0].kind, "running_with_receipt");
        assert_eq!(snap.drifts[0].unit_id, "u1");
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn drift_done_without_receipt() {
        let dir = unique_dir("drift_done_without_receipt");
        write_state(&dir, serde_json::json!([{"id":"u1","status":"done"}]));
        let snap = snapshot(dir.to_str().unwrap()).unwrap();
        assert_eq!(snap.drifts.len(), 1);
        assert_eq!(snap.drifts[0].kind, "done_without_receipt");
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn drift_failed_receipt_passed() {
        let dir = unique_dir("drift_failed_receipt_passed");
        write_state(&dir, serde_json::json!([{"id":"u1","status":"failed"}]));
        write_receipt(&dir, "u1", r#"{"test_pass":true}"#);
        let snap = snapshot(dir.to_str().unwrap()).unwrap();
        assert_eq!(snap.drifts.len(), 1);
        assert_eq!(snap.drifts[0].kind, "failed_receipt_passed");
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn missing_state_errors() {
        let dir = unique_dir("missing_state_errors");
        let res = snapshot(dir.to_str().unwrap());
        match res {
            Err(JobStateError::MissingState(_)) => {}
            other => panic!("expected MissingState, got {:?}", other),
        }
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn corrupt_receipt_errors() {
        let dir = unique_dir("corrupt_receipt_errors");
        write_state(&dir, serde_json::json!([{"id":"u1","status":"done"}]));
        write_receipt(&dir, "u1", "not json at all");
        let res = snapshot(dir.to_str().unwrap());
        match res {
            Err(JobStateError::InvalidReceipt(_, _)) => {}
            other => panic!("expected InvalidReceipt, got {:?}", other),
        }
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn orphan_tmp_listed() {
        let dir = unique_dir("orphan_tmp_listed");
        write_state(&dir, serde_json::json!([]));
        fs::write(dir.join("state.tmp-123"), "x").unwrap();
        fs::write(dir.join("state.tmp-456"), "y").unwrap();
        let snap = snapshot(dir.to_str().unwrap()).unwrap();
        assert_eq!(
            snap.orphan_tmp_files,
            vec!["state.tmp-123".to_string(), "state.tmp-456".to_string()]
        );
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn unknown_status_errors() {
        let dir = unique_dir("unknown_status_errors");
        write_state(&dir, serde_json::json!([{"id":"u1","status":"wedged"}]));
        let res = snapshot(dir.to_str().unwrap());
        match res {
            Err(JobStateError::InvalidState(_)) => {}
            other => panic!("expected InvalidState, got {:?}", other),
        }
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn membrane_smoke() {
        let o = JobState;
        assert_eq!(o.name(), "job-state");
        assert_eq!(o.layer(), Layer::Global);
        assert_eq!(o.mutation_class(), MutationClass::ReadOnly);
        let ins = o.inputs();
        assert_eq!(ins.len(), 1);
        assert_eq!(ins[0].name, "Text");
        let outs = o.outputs();
        assert_eq!(outs.len(), 1);
        assert_eq!(outs[0].name, "JobState");

        let dir = unique_dir("membrane_smoke");
        write_state(&dir, serde_json::json!([{"id":"u1","status":"done"}]));
        let input_json = serde_json::json!({
            "op": "snapshot",
            "job_dir": dir.to_str().unwrap()
        });
        let input = TypedValue::new(
            TypeRef::new(Layer::Global, "Text"),
            serde_json::json!(serde_json::to_string(&input_json).unwrap()),
        );
        let out = o.execute(&[input]).unwrap();
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].type_ref.name, "JobState");
        let data: JobStateData = serde_json::from_value(out[0].data.clone()).unwrap();
        let snap: JobSnapshot = serde_json::from_str(&data.json).unwrap();
        assert_eq!(snap.units.len(), 1);
        assert_eq!(snap.units[0].id, "u1");
        fs::remove_dir_all(&dir).ok();
    }
}