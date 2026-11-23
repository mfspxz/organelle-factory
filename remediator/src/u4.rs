use organelle_core::{Layer, MutationClass, Organelle, OrganelleError, TypeRef, TypedValue};
use serde::{Deserialize, Serialize};
use std::fs;
use std::io::{self, Write};
use std::path::Path;
use std::process;
use std::time::SystemTime;
use thiserror::Error;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProbeVerdict {
    Green,
    RedEperm,
    RedEdquot,
    RedEnospc,
    RedReadback,
    RedOther,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProbeResult {
    pub verdict: ProbeVerdict,
    pub dir: String,
    pub bytes_written: usize,
    pub detail: String,
}

#[derive(Debug, Error)]
pub enum ProbeError {
    #[error("probe dir missing: {0}")]
    MissingDir(String),
    #[error("probe failed: {0}")]
    Failed(String),
}

struct ProbeFileGuard {
    path: std::path::PathBuf,
}

impl Drop for ProbeFileGuard {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

fn classify_io_error(err: &io::Error) -> (ProbeVerdict, String) {
    match err.raw_os_error() {
        Some(1) => (ProbeVerdict::RedEperm, "EPERM".to_string()),
        Some(122) => (ProbeVerdict::RedEdquot, "EDQUOT".to_string()),
        Some(28) => (ProbeVerdict::RedEnospc, "ENOSPC".to_string()),
        Some(5) => (ProbeVerdict::RedOther, "EIO".to_string()),
        _ => {
            let detail = format!("{}", err);
            let detail = if detail.len() > 200 { detail[..200].to_string() } else { detail };
            (ProbeVerdict::RedOther, detail)
        }
    }
}

pub fn probe(dir: &str) -> Result<ProbeResult, ProbeError> {
    let path = Path::new(dir);
    if !path.exists() || !path.is_dir() {
        return Err(ProbeError::MissingDir(dir.to_string()));
    }

    let pid = process::id();
    let nanos = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let filename = format!("remediator-probe-{}-{}", pid, nanos);
    let file_path = path.join(filename);

    let payload: [u8; 100] = {
        let mut arr = [b'x'; 100];
        let prefix = b"factory-remediator probe ";
        arr[..prefix.len()].copy_from_slice(prefix);
        arr
    };

    let file = match fs::File::create(&file_path) {
        Ok(f) => f,
        Err(e) => {
            let (verdict, detail) = classify_io_error(&e);
            return Ok(ProbeResult {
                verdict,
                dir: dir.to_string(),
                bytes_written: 0,
                detail,
            });
        }
    };

    let _guard = ProbeFileGuard {
        path: file_path.clone(),
    };

    let mut file = file;
    if let Err(e) = file.write_all(&payload) {
        let (verdict, detail) = classify_io_error(&e);
        return Ok(ProbeResult {
            verdict,
            dir: dir.to_string(),
            bytes_written: 0,
            detail,
        });
    }

    if let Err(e) = file.sync_all() {
        let (verdict, detail) = classify_io_error(&e);
        return Ok(ProbeResult {
            verdict,
            dir: dir.to_string(),
            bytes_written: 0,
            detail,
        });
    }

    let read_back = match fs::read(&file_path) {
        Ok(b) => b,
        Err(e) => {
            let (verdict, detail) = classify_io_error(&e);
            return Ok(ProbeResult {
                verdict,
                dir: dir.to_string(),
                bytes_written: 0,
                detail,
            });
        }
    };

    if read_back != payload {
        return Ok(ProbeResult {
            verdict: ProbeVerdict::RedReadback,
            dir: dir.to_string(),
            bytes_written: 0,
            detail: "readback mismatch".to_string(),
        });
    }

    Ok(ProbeResult {
        verdict: ProbeVerdict::Green,
        dir: dir.to_string(),
        bytes_written: 100,
        detail: "ok".to_string(),
    })
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OverlayProbeData {
    pub json: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OverlayProbe;

impl Organelle for OverlayProbe {
    fn name(&self) -> &str {
        "overlay-probe"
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
        vec![TypeRef::new(Layer::Global, "OverlayProbe")]
    }

    fn execute(&self, inputs: &[TypedValue]) -> Result<Vec<TypedValue>, OrganelleError> {
        let input_text = inputs
            .get(0)
            .and_then(|v| v.data.as_str())
            .ok_or_else(|| OrganelleError::ExecutionFailed("expected string".into()))?;

        let request: serde_json::Value = serde_json::from_str(input_text)
            .map_err(|e| OrganelleError::ExecutionFailed(format!("invalid JSON: {}", e)))?;

        let op = request
            .get("op")
            .and_then(|v| v.as_str())
            .ok_or_else(|| OrganelleError::ExecutionFailed("missing op".into()))?;

        if op != "probe" {
            return Err(OrganelleError::ExecutionFailed("unknown op".into()));
        }

        let dir = request
            .get("dir")
            .and_then(|v| v.as_str())
            .ok_or_else(|| OrganelleError::ExecutionFailed("missing dir".into()))?;

        let result = probe(dir).map_err(|e| OrganelleError::ExecutionFailed(e.to_string()))?;

        let json = serde_json::to_string(&result)
            .map_err(|e| OrganelleError::ExecutionFailed(format!("serialize failed: {}", e)))?;

        let output = TypedValue::new(
            TypeRef::new(Layer::Global, "OverlayProbe"),
            serde_json::json!({ "json": json }),
        );

        Ok(vec![output])
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::PathBuf;

    fn make_test_dir(test_name: &str) -> PathBuf {
        let pid = process::id();
        let nanos = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let dir_name = format!("{}-{}-{}", test_name, pid, nanos);
        let path = std::env::temp_dir().join(dir_name);
        fs::create_dir_all(&path).unwrap();
        path
    }

    #[test]
    fn probe_green_on_healthy_dir() {
        let dir = make_test_dir("probe_green_on_healthy_dir");
        let result = probe(dir.to_str().unwrap()).unwrap();
        assert_eq!(result.verdict, ProbeVerdict::Green);
        assert_eq!(result.bytes_written, 100);
        assert_eq!(result.detail, "ok");
        let entries: Vec<_> = fs::read_dir(&dir).unwrap().collect();
        assert!(entries.is_empty(), "probe file should be removed");
        fs::remove_dir(&dir).unwrap();
    }

    #[test]
    fn probe_file_removed_on_readback_path() {
        let dir = make_test_dir("probe_file_removed_on_readback_path");
        let result = probe(dir.to_str().unwrap()).unwrap();
        assert_eq!(result.verdict, ProbeVerdict::Green);
        let entries: Vec<_> = fs::read_dir(&dir).unwrap().collect();
        assert!(entries.is_empty(), "probe file should be removed even on readback path");
        fs::remove_dir(&dir).unwrap();
    }

    #[test]
    fn missing_dir_errors() {
        let dir = "/this/path/does/not/exist/12345";
        let result = probe(dir);
        assert!(matches!(result, Err(ProbeError::MissingDir(_))));
    }

    #[test]
    fn error_classification_table() {
        let e1 = io::Error::from_raw_os_error(1);
        let (v1, _) = classify_io_error(&e1);
        assert_eq!(v1, ProbeVerdict::RedEperm);

        let e122 = io::Error::from_raw_os_error(122);
        let (v122, _) = classify_io_error(&e122);
        assert_eq!(v122, ProbeVerdict::RedEdquot);

        let e28 = io::Error::from_raw_os_error(28);
        let (v28, _) = classify_io_error(&e28);
        assert_eq!(v28, ProbeVerdict::RedEnospc);

        let e5 = io::Error::from_raw_os_error(5);
        let (v5, d5) = classify_io_error(&e5);
        assert_eq!(v5, ProbeVerdict::RedOther);
        assert_eq!(d5, "EIO");

        let e13 = io::Error::from_raw_os_error(13);
        let (v13, _) = classify_io_error(&e13);
        assert_eq!(v13, ProbeVerdict::RedOther);
    }

    #[test]
    fn membrane_smoke() {
        let o = OverlayProbe;
        assert_eq!(o.name(), "overlay-probe");
        assert_eq!(o.layer(), Layer::Global);
        assert_eq!(o.mutation_class(), MutationClass::Write);
        assert_eq!(o.inputs(), vec![TypeRef::new(Layer::Global, "Text")]);
        assert_eq!(o.outputs(), vec![TypeRef::new(Layer::Global, "OverlayProbe")]);

        let dir = make_test_dir("membrane_smoke");
        let input_json = serde_json::json!({ "op": "probe", "dir": dir.to_str().unwrap() }).to_string();
        let input = TypedValue::new(TypeRef::new(Layer::Global, "Text"), serde_json::json!(input_json));
        let outputs = o.execute(&[input]).unwrap();
        assert_eq!(outputs.len(), 1);
        let output_data = &outputs[0].data;
        let probe_json = output_data.get("json").and_then(|v| v.as_str()).unwrap();
        let result: ProbeResult = serde_json::from_str(probe_json).unwrap();
        assert_eq!(result.verdict, ProbeVerdict::Green);
        fs::remove_dir(&dir).unwrap();
    }
}