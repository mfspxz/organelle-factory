use organelle_core::{Layer, MutationClass, Organelle, OrganelleError, TypeRef, TypedValue};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ResetReport {
    pub unit: String,
    pub before: String,
    pub after: String,
    pub receipt_summary: String,
    pub verified_on_reread: bool,
}

#[derive(Debug, thiserror::Error)]
pub enum StateWriterError {
    #[error("state file missing: {0}")]
    MissingState(String),
    #[error("state file invalid: {0}")]
    InvalidState(String),
    #[error("unit {0} not in state")]
    UnknownUnit(String),
    #[error("unit {0} status is {1:?}, not failed; only failed units get reset")]
    NotFailed(String, String),
    #[error("reset did not land on re-read, state still shows {0:?}")]
    ResetNotVerified(String),
    #[error("write failed: {0}")]
    WriteFailed(String),
    #[error("io error: {0}")]
    Io(String),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StateWriterData {
    pub json: String,
}

pub fn sync_dir(dir: &str) -> Result<(), StateWriterError> {
    let f = File::open(dir).map_err(|e| StateWriterError::Io(format!("{}: {}", dir, e)))?;
    f.sync_all()
        .map_err(|e| StateWriterError::WriteFailed(format!("dir fsync {}: {}", dir, e)))?;
    Ok(())
}

pub fn atomic_write_state(state_path: &str, content: &str) -> Result<(), StateWriterError> {
    let path = Path::new(state_path);
    let parent = path
        .parent()
        .ok_or_else(|| StateWriterError::WriteFailed(format!("no parent dir for {}", state_path)))?;
    let pid = std::process::id();
    let tmp_name = format!(
        "{}.tmp-{}",
        path.file_name()
            .and_then(|s| s.to_str())
            .ok_or_else(|| StateWriterError::WriteFailed("bad state path".into()))?,
        pid
    );
    let tmp_path: PathBuf = parent.join(&tmp_name);

    let write_result = (|| -> Result<(), StateWriterError> {
        let mut f = File::create(&tmp_path)
            .map_err(|e| StateWriterError::WriteFailed(format!("create temp: {}", e)))?;
        f.write_all(content.as_bytes())
            .map_err(|e| StateWriterError::WriteFailed(format!("write temp: {}", e)))?;
        f.sync_all()
            .map_err(|e| StateWriterError::WriteFailed(format!("fsync temp: {}", e)))?;
        drop(f);
        fs::rename(&tmp_path, path)
            .map_err(|e| StateWriterError::WriteFailed(format!("rename: {}", e)))?;
        let parent_str = parent
            .to_str()
            .ok_or_else(|| StateWriterError::WriteFailed("bad parent path".into()))?;
        sync_dir(parent_str)?;
        Ok(())
    })();

    if let Err(e) = write_result {
        let _ = fs::remove_file(&tmp_path);
        return Err(e);
    }

    let mut back = Vec::new();
    File::open(path)
        .map_err(|e| StateWriterError::WriteFailed(format!("read-back open: {}", e)))?
        .read_to_end(&mut back)
        .map_err(|e| StateWriterError::WriteFailed(format!("read-back read: {}", e)))?;
    if back != content.as_bytes() {
        return Err(StateWriterError::WriteFailed("read-back mismatch".into()));
    }
    Ok(())
}

fn read_state_doc(job_dir: &str) -> Result<serde_json::Value, StateWriterError> {
    let state_path = Path::new(job_dir).join("state.json");
    let state_str = state_path.to_string_lossy().to_string();
    let bytes = match fs::read(&state_path) {
        Ok(b) => b,
        Err(e) => {
            if e.kind() == std::io::ErrorKind::NotFound {
                return Err(StateWriterError::MissingState(state_str));
            }
            return Err(StateWriterError::Io(format!("{}: {}", state_str, e)));
        }
    };
    let text = String::from_utf8(bytes)
        .map_err(|e| StateWriterError::InvalidState(format!("{}: {}", state_str, e)))?;
    serde_json::from_str(&text)
        .map_err(|e| StateWriterError::InvalidState(format!("{}: {}", state_str, e)))
}

fn find_unit_mut<'a>(
    doc: &'a mut serde_json::Value,
    unit_id: &str,
) -> Option<&'a mut serde_json::Map<String, serde_json::Value>> {
    let units = doc.get_mut("units")?.as_array_mut()?;
    for row in units.iter_mut() {
        if let Some(obj) = row.as_object_mut() {
            if obj.get("id").and_then(|v| v.as_str()) == Some(unit_id) {
                return Some(obj);
            }
        }
    }
    None
}

fn find_unit<'a>(
    doc: &'a serde_json::Value,
    unit_id: &str,
) -> Option<&'a serde_json::Map<String, serde_json::Value>> {
    let units = doc.get("units")?.as_array()?;
    for row in units.iter() {
        if let Some(obj) = row.as_object() {
            if obj.get("id").and_then(|v| v.as_str()) == Some(unit_id) {
                return Some(obj);
            }
        }
    }
    None
}

fn render_field(v: Option<&serde_json::Value>) -> String {
    match v {
        Some(serde_json::Value::String(s)) => s.clone(),
        Some(serde_json::Value::Bool(b)) => b.to_string(),
        Some(serde_json::Value::Number(n)) => n.to_string(),
        Some(serde_json::Value::Null) | None => "?".to_string(),
        Some(other) => other.to_string(),
    }
}

pub fn reset_unit(job_dir: &str, unit_id: &str) -> Result<ResetReport, StateWriterError> {
    let mut doc = read_state_doc(job_dir)?;

    let (status, receipt_path_opt) = {
        let row = find_unit(&doc, unit_id).ok_or_else(|| StateWriterError::UnknownUnit(unit_id.to_string()))?;
        let status = row
            .get("status")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let rp = row
            .get("receipt_path")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string());
        (status, rp)
    };

    if status != "failed" {
        return Err(StateWriterError::NotFailed(unit_id.to_string(), status));
    }

    let receipt_path = receipt_path_opt.unwrap_or_else(|| {
        Path::new(job_dir)
            .join("receipts")
            .join("units")
            .join(format!("{}.receipt.json", unit_id))
            .to_string_lossy()
            .to_string()
    });

    let receipt_summary = if Path::new(&receipt_path).exists() {
        let bytes = fs::read(&receipt_path)
            .map_err(|e| StateWriterError::Io(format!("{}: {}", receipt_path, e)))?;
        let text = String::from_utf8(bytes)
            .map_err(|e| StateWriterError::InvalidState(format!("{}: {}", receipt_path, e)))?;
        let receipt: serde_json::Value = serde_json::from_str(&text)
            .map_err(|e| StateWriterError::InvalidState(format!("{}: {}", receipt_path, e)))?;
        let provider = render_field(receipt.get("provider"));
        let valence = render_field(receipt.get("valence"));
        let exit_code = render_field(receipt.get("exit_code"));
        let timed_out = render_field(receipt.get("timed_out"));
        let repair_attempts = render_field(receipt.get("repair_attempts"));
        format!(
            "provider={} valence={} exit_code={} timed_out={} repair_attempts={}",
            provider, valence, exit_code, timed_out, repair_attempts
        )
    } else {
        "receipt missing".to_string()
    };

    {
        let row = find_unit_mut(&mut doc, unit_id)
            .ok_or_else(|| StateWriterError::UnknownUnit(unit_id.to_string()))?;
        row.insert("status".to_string(), serde_json::Value::String("pending".to_string()));
        row.remove("receipt");
        row.remove("note");
    }

    let serialized = serde_json::to_string_pretty(&doc)
        .map_err(|e| StateWriterError::WriteFailed(format!("serialize: {}", e)))?;
    let content = format!("{}\n", serialized);
    let state_path = Path::new(job_dir).join("state.json");
    let state_path_str = state_path.to_string_lossy().to_string();
    atomic_write_state(&state_path_str, &content)?;

    let verify_doc = read_state_doc(job_dir)?;
    let verify_status = find_unit(&verify_doc, unit_id)
        .and_then(|r| r.get("status"))
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    if verify_status != "pending" {
        return Err(StateWriterError::ResetNotVerified(verify_status));
    }

    Ok(ResetReport {
        unit: unit_id.to_string(),
        before: "failed".to_string(),
        after: "pending".to_string(),
        receipt_summary,
        verified_on_reread: true,
    })
}

pub fn apply_statuses(
    job_dir: &str,
    changes: &[(String, String)],
) -> Result<Vec<String>, StateWriterError> {
    let mut doc = read_state_doc(job_dir)?;

    for (unit_id, new_status) in changes {
        match new_status.as_str() {
            "pending" | "running" | "done" | "failed" => {}
            other => {
                return Err(StateWriterError::InvalidState(format!(
                    "invalid status {:?} for unit {}",
                    other, unit_id
                )))
            }
        }
        let row = find_unit_mut(&mut doc, unit_id)
            .ok_or_else(|| StateWriterError::UnknownUnit(unit_id.clone()))?;
        row.insert(
            "status".to_string(),
            serde_json::Value::String(new_status.clone()),
        );
    }

    let serialized = serde_json::to_string_pretty(&doc)
        .map_err(|e| StateWriterError::WriteFailed(format!("serialize: {}", e)))?;
    let content = format!("{}\n", serialized);
    let state_path = Path::new(job_dir).join("state.json");
    let state_path_str = state_path.to_string_lossy().to_string();
    atomic_write_state(&state_path_str, &content)?;

    let verify_doc = read_state_doc(job_dir)?;
    for (unit_id, new_status) in changes {
        let got = find_unit(&verify_doc, unit_id)
            .and_then(|r| r.get("status"))
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        if &got != new_status {
            return Err(StateWriterError::ResetNotVerified(unit_id.clone()));
        }
    }

    Ok(changes.iter().map(|(u, _)| u.clone()).collect())
}

pub fn backup_state(job_dir: &str, backup_path: &str) -> Result<String, StateWriterError> {
    let state_path = Path::new(job_dir).join("state.json");
    let state_path_str = state_path.to_string_lossy().to_string();
    let bytes = fs::read(&state_path).map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            StateWriterError::MissingState(state_path_str.clone())
        } else {
            StateWriterError::Io(format!("{}: {}", state_path_str, e))
        }
    })?;

    let backup = Path::new(backup_path);
    let backup_parent = backup.parent().ok_or_else(|| {
        StateWriterError::WriteFailed(format!("no parent dir for backup {}", backup_path))
    })?;
    let pid = std::process::id();
    let tmp_name = format!(
        "{}.tmp-{}",
        backup
            .file_name()
            .and_then(|s| s.to_str())
            .ok_or_else(|| StateWriterError::WriteFailed("bad backup path".into()))?,
        pid
    );
    let tmp_path = backup_parent.join(&tmp_name);

    let write_result = (|| -> Result<(), StateWriterError> {
        let mut f = File::create(&tmp_path)
            .map_err(|e| StateWriterError::WriteFailed(format!("create backup temp: {}", e)))?;
        f.write_all(&bytes)
            .map_err(|e| StateWriterError::WriteFailed(format!("write backup temp: {}", e)))?;
        f.sync_all()
            .map_err(|e| StateWriterError::WriteFailed(format!("fsync backup temp: {}", e)))?;
        drop(f);
        fs::rename(&tmp_path, backup)
            .map_err(|e| StateWriterError::WriteFailed(format!("rename backup: {}", e)))?;
        let parent_str = backup_parent
            .to_str()
            .ok_or_else(|| StateWriterError::WriteFailed("bad backup parent path".into()))?;
        sync_dir(parent_str)?;
        Ok(())
    })();

    if let Err(e) = write_result {
        let _ = fs::remove_file(&tmp_path);
        return Err(e);
    }

    let mut back = Vec::new();
    File::open(backup)
        .map_err(|e| StateWriterError::WriteFailed(format!("read-back backup open: {}", e)))?
        .read_to_end(&mut back)
        .map_err(|e| StateWriterError::WriteFailed(format!("read-back backup read: {}", e)))?;
    let mut hasher = Sha256::new();
    hasher.update(&back);
    let digest = hasher.finalize();
    Ok(hex::encode(digest))
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StateWriter;

impl Organelle for StateWriter {
    fn name(&self) -> &str {
        "state-writer"
    }
    fn layer(&self) -> Layer {
        Layer::Global
    }
    fn mutation_class(&self) -> MutationClass {
        MutationClass::Write
    }
    fn inputs(&self) -> Vec<TypeRef> {
        vec![TypeRef::new(Layer::Global, "Text")]
    }
    fn outputs(&self) -> Vec<TypeRef> {
        vec![TypeRef::new(Layer::Global, "StateWriter")]
    }
    fn execute(&self, inputs: &[TypedValue]) -> Result<Vec<TypedValue>, OrganelleError> {
        let input = inputs
            .first()
            .ok_or_else(|| OrganelleError::ExecutionFailed("missing input".into()))?;
        let text = input
            .data
            .as_str()
            .ok_or_else(|| OrganelleError::ExecutionFailed("expected string".into()))?;
        let req: serde_json::Value = serde_json::from_str(text)
            .map_err(|e| OrganelleError::ExecutionFailed(format!("parse input: {}", e)))?;
        let op = req
            .get("op")
            .and_then(|v| v.as_str())
            .ok_or_else(|| OrganelleError::ExecutionFailed("missing op".into()))?;

        let json = match op {
            "reset" => {
                let job_dir = req
                    .get("job_dir")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| OrganelleError::ExecutionFailed("missing job_dir".into()))?;
                let unit = req
                    .get("unit")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| OrganelleError::ExecutionFailed("missing unit".into()))?;
                let report = reset_unit(job_dir, unit)
                    .map_err(|e| OrganelleError::ExecutionFailed(e.to_string()))?;
                serde_json::to_string(&report)
                    .map_err(|e| OrganelleError::ExecutionFailed(format!("serialize: {}", e)))?
            }
            "apply" => {
                let job_dir = req
                    .get("job_dir")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| OrganelleError::ExecutionFailed("missing job_dir".into()))?;
                let changes_val = req
                    .get("changes")
                    .and_then(|v| v.as_array())
                    .ok_or_else(|| OrganelleError::ExecutionFailed("missing changes".into()))?;
                let mut changes: Vec<(String, String)> = Vec::new();
                for c in changes_val {
                    let arr = c
                        .as_array()
                        .ok_or_else(|| OrganelleError::ExecutionFailed("bad change entry".into()))?;
                    if arr.len() != 2 {
                        return Err(OrganelleError::ExecutionFailed("bad change entry".into()));
                    }
                    let u = arr[0]
                        .as_str()
                        .ok_or_else(|| OrganelleError::ExecutionFailed("bad unit".into()))?
                        .to_string();
                    let s = arr[1]
                        .as_str()
                        .ok_or_else(|| OrganelleError::ExecutionFailed("bad status".into()))?
                        .to_string();
                    changes.push((u, s));
                }
                let changed = apply_statuses(job_dir, &changes)
                    .map_err(|e| OrganelleError::ExecutionFailed(e.to_string()))?;
                serde_json::json!({ "changed": changed }).to_string()
            }
            "backup" => {
                let job_dir = req
                    .get("job_dir")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| OrganelleError::ExecutionFailed("missing job_dir".into()))?;
                let backup_path = req
                    .get("backup_path")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| OrganelleError::ExecutionFailed("missing backup_path".into()))?;
                let sha = backup_state(job_dir, backup_path)
                    .map_err(|e| OrganelleError::ExecutionFailed(e.to_string()))?;
                serde_json::json!({ "sha256": sha }).to_string()
            }
            other => {
                return Err(OrganelleError::ExecutionFailed(format!(
                    "unknown op: {}",
                    other
                )))
            }
        };

        Ok(vec![TypedValue::new(
            TypeRef::new(Layer::Global, "StateWriter"),
            serde_json::json!(json),
        )])
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn unique_dir(test_name: &str) -> PathBuf {
        let pid = std::process::id();
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!("sw-{}-{}-{}", test_name, pid, nanos));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn fixture_state(dir: &Path) {
        let state = serde_json::json!({
            "units": [
                {"id": "u1", "status": "done"},
                {"id": "u2", "status": "failed", "worktree": "/wt/u2", "receipt_path": dir.join("receipts/units/u2.receipt.json").to_string_lossy()},
                {"id": "u3", "status": "running"}
            ]
        });
        let content = format!("{}\n", serde_json::to_string_pretty(&state).unwrap());
        fs::write(dir.join("state.json"), content).unwrap();
        let receipts = dir.join("receipts").join("units");
        fs::create_dir_all(&receipts).unwrap();
        let receipt = serde_json::json!({
            "provider": "deepseek",
            "valence": "Negative",
            "exit_code": 1,
            "timed_out": false,
            "repair_attempts": 1
        });
        fs::write(
            receipts.join("u2.receipt.json"),
            serde_json::to_string(&receipt).unwrap(),
        )
        .unwrap();
    }

    fn read_state(dir: &Path) -> serde_json::Value {
        let s = fs::read_to_string(dir.join("state.json")).unwrap();
        serde_json::from_str(&s).unwrap()
    }

    fn unit_status(doc: &serde_json::Value, id: &str) -> String {
        doc.get("units")
            .and_then(|v| v.as_array())
            .unwrap()
            .iter()
            .find(|r| r.get("id").and_then(|v| v.as_str()) == Some(id))
            .and_then(|r| r.get("status"))
            .and_then(|v| v.as_str())
            .unwrap()
            .to_string()
    }

    #[test]
    fn reset_failed_unit_pending() {
        let dir = unique_dir("reset_failed_unit_pending");
        fixture_state(&dir);
        let report = reset_unit(dir.to_str().unwrap(), "u2").unwrap();
        assert_eq!(report.before, "failed");
        assert_eq!(report.after, "pending");
        assert!(report.verified_on_reread);
        assert!(report.receipt_summary.contains("provider=deepseek"));
        let doc = read_state(&dir);
        assert_eq!(unit_status(&doc, "u2"), "pending");
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn reset_refuses_done_unit() {
        let dir = unique_dir("reset_refuses_done_unit");
        fixture_state(&dir);
        let err = reset_unit(dir.to_str().unwrap(), "u1").unwrap_err();
        assert!(matches!(err, StateWriterError::NotFailed(_, _)));
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn reset_refuses_running_unit() {
        let dir = unique_dir("reset_refuses_running_unit");
        fixture_state(&dir);
        let err = reset_unit(dir.to_str().unwrap(), "u3").unwrap_err();
        assert!(matches!(err, StateWriterError::NotFailed(_, _)));
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn reset_unknown_unit_errors() {
        let dir = unique_dir("reset_unknown_unit_errors");
        fixture_state(&dir);
        let err = reset_unit(dir.to_str().unwrap(), "u9").unwrap_err();
        assert!(matches!(err, StateWriterError::UnknownUnit(_)));
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn reset_drops_receipt_note_keys() {
        let dir = unique_dir("reset_drops_receipt_note_keys");
        let state = serde_json::json!({
            "units": [
                {"id": "u2", "status": "failed", "worktree": "/wt/u2", "receipt_path": dir.join("receipts/units/u2.receipt.json").to_string_lossy(), "receipt": {"x": 1}, "note": "hello"}
            ]
        });
        let content = format!("{}\n", serde_json::to_string_pretty(&state).unwrap());
        fs::write(dir.join("state.json"), content).unwrap();
        let receipts = dir.join("receipts").join("units");
        fs::create_dir_all(&receipts).unwrap();
        let receipt = serde_json::json!({
            "provider": "deepseek", "valence": "Negative", "exit_code": 1,
            "timed_out": false, "repair_attempts": 1
        });
        fs::write(receipts.join("u2.receipt.json"), serde_json::to_string(&receipt).unwrap()).unwrap();

        reset_unit(dir.to_str().unwrap(), "u2").unwrap();
        let doc = read_state(&dir);
        let row = doc
            .get("units")
            .and_then(|v| v.as_array())
            .unwrap()
            .iter()
            .find(|r| r.get("id").and_then(|v| v.as_str()) == Some("u2"))
            .unwrap()
            .as_object()
            .unwrap();
        assert!(row.get("receipt").is_none());
        assert!(row.get("note").is_none());
        assert_eq!(row.get("worktree").and_then(|v| v.as_str()), Some("/wt/u2"));
        assert!(row.get("receipt_path").is_some());
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn reset_missing_receipt_warns_not_errors() {
        let dir = unique_dir("reset_missing_receipt_warns_not_errors");
        fixture_state(&dir);
        fs::remove_file(dir.join("receipts/units/u2.receipt.json")).unwrap();
        let report = reset_unit(dir.to_str().unwrap(), "u2").unwrap();
        assert_eq!(report.receipt_summary, "receipt missing");
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn atomic_write_no_temp_left() {
        let dir = unique_dir("atomic_write_no_temp_left");
        let state_path = dir.join("state.json");
        atomic_write_state(state_path.to_str().unwrap(), "hello\n").unwrap();
        let mut found = false;
        for entry in fs::read_dir(&dir).unwrap() {
            let e = entry.unwrap();
            let name = e.file_name().to_string_lossy().to_string();
            if name.contains(".tmp-") {
                found = true;
            }
        }
        assert!(!found);
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn write_failure_leaves_original() {
        let dir = unique_dir("write_failure_leaves_original");
        let state_path = dir.join("state.json");
        fs::write(&state_path, "original\n").unwrap();
        // Make dir read-only
        let mut perms = fs::metadata(&dir).unwrap().permissions();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            perms.set_mode(0o555);
        }
        #[cfg(not(unix))]
        {
            perms.set_readonly(true);
        }
        fs::set_permissions(&dir, perms).unwrap();

        let res = atomic_write_state(state_path.to_str().unwrap(), "new\n");

        // Restore perms to read
        let mut perms = fs::metadata(&dir).unwrap().permissions();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            perms.set_mode(0o755);
        }
        #[cfg(not(unix))]
        {
            perms.set_readonly(false);
        }
        fs::set_permissions(&dir, perms).unwrap();

        // If running as root, the write may succeed despite read-only dir; skip the
        // failure assertion in that case but still verify the original is intact.
        let is_root = {
            #[cfg(unix)]
            {
                // SAFETY: geteuid is always safe to call.
                unsafe { libc_geteuid() == 0 }
            }
            #[cfg(not(unix))]
            {
                false
            }
        };

        if !is_root {
            assert!(matches!(res, Err(StateWriterError::WriteFailed(_))));
        }

        let after = fs::read_to_string(&state_path).unwrap();
        if is_root {
            // Root bypassed the permission check; the write may have succeeded.
            // Just ensure no torn state: either original or the new content.
            assert!(after == "original\n" || after == "new\n");
        } else {
            assert_eq!(after, "original\n");
        }
        fs::remove_dir_all(&dir).ok();
    }

    #[cfg(unix)]
    extern "C" {
        #[link_name = "geteuid"]
        fn libc_geteuid() -> u32;
    }

    #[test]
    fn apply_batch_atomic() {
        let dir = unique_dir("apply_batch_atomic");
        fixture_state(&dir);
        let changes = vec![
            ("u2".to_string(), "pending".to_string()),
            ("u3".to_string(), "pending".to_string()),
        ];
        let changed = apply_statuses(dir.to_str().unwrap(), &changes).unwrap();
        assert_eq!(changed, vec!["u2".to_string(), "u3".to_string()]);
        let doc = read_state(&dir);
        assert_eq!(unit_status(&doc, "u2"), "pending");
        assert_eq!(unit_status(&doc, "u3"), "pending");
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn apply_bad_status_rejected() {
        let dir = unique_dir("apply_bad_status_rejected");
        fixture_state(&dir);
        let before = fs::read(dir.join("state.json")).unwrap();
        let changes = vec![("u2".to_string(), "wedged".to_string())];
        let err = apply_statuses(dir.to_str().unwrap(), &changes).unwrap_err();
        assert!(matches!(err, StateWriterError::InvalidState(_)));
        let after = fs::read(dir.join("state.json")).unwrap();
        assert_eq!(before, after);
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn backup_copies_and_hashes() {
        let dir = unique_dir("backup_copies_and_hashes");
        fixture_state(&dir);
        let backup_dir = dir.join("backups");
        fs::create_dir_all(&backup_dir).unwrap();
        let backup_path = backup_dir.join("state.bak.json");
        let sha = backup_state(dir.to_str().unwrap(), backup_path.to_str().unwrap()).unwrap();
        let original = fs::read(dir.join("state.json")).unwrap();
        let backup_bytes = fs::read(&backup_path).unwrap();
        assert_eq!(original, backup_bytes);
        let mut hasher = Sha256::new();
        hasher.update(&original);
        let expected = hex::encode(hasher.finalize());
        assert_eq!(sha, expected);
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn sync_dir_succeeds_on_real_dir() {
        let dir = unique_dir("sync_dir_succeeds_on_real_dir");
        assert!(sync_dir(dir.to_str().unwrap()).is_ok());
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn sync_dir_errors_on_missing_dir() {
        let dir = unique_dir("sync_dir_errors_on_missing_dir");
        let missing = dir.join("nope");
        assert!(sync_dir(missing.to_str().unwrap()).is_err());
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn atomic_write_dir_fsync_succeeds() {
        let dir = unique_dir("atomic_write_dir_fsync_succeeds");
        let state_path = dir.join("state.json");
        let content = "{\"x\":1}\n";
        atomic_write_state(state_path.to_str().unwrap(), content).unwrap();
        let got = fs::read_to_string(&state_path).unwrap();
        assert_eq!(got, content);
        for entry in fs::read_dir(&dir).unwrap() {
            let e = entry.unwrap();
            let name = e.file_name().to_string_lossy().to_string();
            assert!(!name.contains(".tmp-"));
        }
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn membrane_smoke() {
        let o = StateWriter;
        assert_eq!(o.name(), "state-writer");
        assert!(matches!(o.layer(), Layer::Global));
        assert!(matches!(o.mutation_class(), MutationClass::Write));
        let ins = o.inputs();
        assert_eq!(ins.len(), 1);
        assert_eq!(ins[0].name, "Text");
        let outs = o.outputs();
        assert_eq!(outs.len(), 1);
        assert_eq!(outs[0].name, "StateWriter");

        let dir = unique_dir("membrane_smoke");
        fixture_state(&dir);
        let req = serde_json::json!({"op": "reset", "job_dir": dir.to_str().unwrap(), "unit": "u2"});
        let input = TypedValue::new(
            TypeRef::new(Layer::Global, "Text"),
            serde_json::json!(req.to_string()),
        );
        let out = o.execute(&[input]).unwrap();
        assert_eq!(out.len(), 1);
        let s = out[0].data.as_str().unwrap();
        assert!(s.contains("\"after\":\"pending\""));
        fs::remove_dir_all(&dir).ok();
    }
}