use organelle_core::{Layer, MutationClass, Organelle, OrganelleError, TypeRef, TypedValue};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FailureClass {
    Timeout,
    EnvironmentIo,
    GenerateFail,
    TypednessFail,
    ScopeReject,
    CrateSetupFail,
    TestFail,
    CollectFail,
    Unknown,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReceiptView {
    pub unit_id: String,
    pub provider: String,
    pub valence: String,
    pub test_pass: bool,
    pub exit_code: Option<i64>,
    pub timed_out: bool,
    pub repair_attempts: i64,
    pub elapsed_secs: f64,
    pub typedness: Option<String>,
    pub test_tail: Vec<String>,
    pub test_tail_first: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Classification {
    pub class: FailureClass,
    pub reason: String,
    pub evidence: Vec<String>,
}

#[derive(Debug, thiserror::Error)]
pub enum ReceiptError {
    #[error("receipt is not valid JSON: {0}")]
    InvalidJson(String),
    #[error("receipt missing required field {0}")]
    MissingField(String),
    #[error("receipt field {0} has wrong type")]
    WrongType(String),
}

fn get_required_string(obj: &serde_json::Map<String, serde_json::Value>, key: &str) -> Result<String, ReceiptError> {
    match obj.get(key) {
        None => Err(ReceiptError::MissingField(key.to_string())),
        Some(serde_json::Value::String(s)) => Ok(s.clone()),
        Some(_) => Err(ReceiptError::WrongType(key.to_string())),
    }
}

fn get_required_bool(obj: &serde_json::Map<String, serde_json::Value>, key: &str) -> Result<bool, ReceiptError> {
    match obj.get(key) {
        None => Err(ReceiptError::MissingField(key.to_string())),
        Some(serde_json::Value::Bool(b)) => Ok(*b),
        Some(_) => Err(ReceiptError::WrongType(key.to_string())),
    }
}

fn get_optional_i64(obj: &serde_json::Map<String, serde_json::Value>, key: &str) -> Result<Option<i64>, ReceiptError> {
    match obj.get(key) {
        None | Some(serde_json::Value::Null) => Ok(None),
        Some(serde_json::Value::Number(n)) => {
            if let Some(i) = n.as_i64() {
                Ok(Some(i))
            } else {
                Err(ReceiptError::WrongType(key.to_string()))
            }
        }
        Some(_) => Err(ReceiptError::WrongType(key.to_string())),
    }
}

fn get_optional_bool(obj: &serde_json::Map<String, serde_json::Value>, key: &str, default: bool) -> Result<bool, ReceiptError> {
    match obj.get(key) {
        None => Ok(default),
        Some(serde_json::Value::Bool(b)) => Ok(*b),
        Some(_) => Err(ReceiptError::WrongType(key.to_string())),
    }
}

fn get_optional_i64_default(obj: &serde_json::Map<String, serde_json::Value>, key: &str, default: i64) -> Result<i64, ReceiptError> {
    match obj.get(key) {
        None => Ok(default),
        Some(serde_json::Value::Number(n)) => {
            if let Some(i) = n.as_i64() {
                Ok(i)
            } else {
                Err(ReceiptError::WrongType(key.to_string()))
            }
        }
        Some(_) => Err(ReceiptError::WrongType(key.to_string())),
    }
}

fn get_optional_f64_default(obj: &serde_json::Map<String, serde_json::Value>, key: &str, default: f64) -> Result<f64, ReceiptError> {
    match obj.get(key) {
        None => Ok(default),
        Some(serde_json::Value::Number(n)) => {
            if let Some(f) = n.as_f64() {
                Ok(f)
            } else {
                Err(ReceiptError::WrongType(key.to_string()))
            }
        }
        Some(_) => Err(ReceiptError::WrongType(key.to_string())),
    }
}

fn get_optional_string(obj: &serde_json::Map<String, serde_json::Value>, key: &str) -> Result<Option<String>, ReceiptError> {
    match obj.get(key) {
        None | Some(serde_json::Value::Null) => Ok(None),
        Some(serde_json::Value::String(s)) => Ok(Some(s.clone())),
        Some(_) => Err(ReceiptError::WrongType(key.to_string())),
    }
}

fn get_optional_string_array(obj: &serde_json::Map<String, serde_json::Value>, key: &str) -> Result<Vec<String>, ReceiptError> {
    match obj.get(key) {
        None => Ok(Vec::new()),
        Some(serde_json::Value::Array(arr)) => {
            let mut out = Vec::with_capacity(arr.len());
            for v in arr {
                match v {
                    serde_json::Value::String(s) => out.push(s.clone()),
                    _ => return Err(ReceiptError::WrongType(key.to_string())),
                }
            }
            Ok(out)
        }
        Some(_) => Err(ReceiptError::WrongType(key.to_string())),
    }
}

pub fn parse_receipt(json_text: &str) -> Result<ReceiptView, ReceiptError> {
    let value: serde_json::Value =
        serde_json::from_str(json_text).map_err(|e| ReceiptError::InvalidJson(e.to_string()))?;
    let obj = match &value {
        serde_json::Value::Object(m) => m,
        _ => return Err(ReceiptError::InvalidJson("top-level value is not an object".to_string())),
    };

    let unit_id = get_required_string(obj, "unit_id")?;
    let provider = get_required_string(obj, "provider")?;
    let valence = get_required_string(obj, "valence")?;
    let test_pass = get_required_bool(obj, "test_pass")?;
    let exit_code = get_optional_i64(obj, "exit_code")?;
    let timed_out = get_optional_bool(obj, "timed_out", false)?;
    let repair_attempts = get_optional_i64_default(obj, "repair_attempts", 0)?;
    let elapsed_secs = get_optional_f64_default(obj, "elapsed_secs", 0.0)?;
    let typedness = get_optional_string(obj, "typedness")?;
    let test_tail = get_optional_string_array(obj, "test_tail")?;
    let test_tail_first = get_optional_string_array(obj, "test_tail_first")?;

    Ok(ReceiptView {
        unit_id,
        provider,
        valence,
        test_pass,
        exit_code,
        timed_out,
        repair_attempts,
        elapsed_secs,
        typedness,
        test_tail,
        test_tail_first,
    })
}

const ENV_IO_SIGNALS: [&str; 6] = [
    "disk I/O error",
    "SQLITE_IOERR",
    "Disk quota exceeded",
    "EDQUOT",
    "EPERM",
    "No space left",
];

fn collect_matching_lines(lines: &[String], needles: &[&str]) -> Vec<String> {
    let mut out = Vec::new();
    for line in lines {
        if needles.iter().any(|n| line.contains(n)) {
            out.push(line.clone());
            if out.len() >= 3 {
                break;
            }
        }
    }
    out
}

pub fn classify(view: &ReceiptView) -> Classification {
    // Rule 1
    if view.timed_out {
        return Classification {
            class: FailureClass::Timeout,
            reason: "rule 1: timed_out".to_string(),
            evidence: vec!["timed_out=true".to_string()],
        };
    }

    // Rule 2
    let env_ev = collect_matching_lines(&view.test_tail, &ENV_IO_SIGNALS);
    if !env_ev.is_empty() {
        return Classification {
            class: FailureClass::EnvironmentIo,
            reason: "rule 2: environment-io signal in tail".to_string(),
            evidence: env_ev,
        };
    }

    // Rule 3
    let gen_ev = collect_matching_lines(&view.test_tail, &["generate failed"]);
    if !gen_ev.is_empty() {
        return Classification {
            class: FailureClass::GenerateFail,
            reason: "rule 3: generate failed".to_string(),
            evidence: gen_ev,
        };
    }

    // Rule 4
    if let Some(t) = &view.typedness {
        if t.starts_with("failed:") {
            return Classification {
                class: FailureClass::TypednessFail,
                reason: "rule 4: typedness failed".to_string(),
                evidence: vec![t.clone()],
            };
        }
    }

    // Rule 5
    let scope_ev = collect_matching_lines(&view.test_tail, &["scope-enforced write rejected"]);
    if !scope_ev.is_empty() {
        return Classification {
            class: FailureClass::ScopeReject,
            reason: "rule 5: scope reject".to_string(),
            evidence: scope_ev,
        };
    }

    // Rule 6
    let crate_ev = collect_matching_lines(&view.test_tail, &["crate setup failed"]);
    if !crate_ev.is_empty() {
        return Classification {
            class: FailureClass::CrateSetupFail,
            reason: "rule 6: crate setup failed".to_string(),
            evidence: crate_ev,
        };
    }

    // Rule 7
    if !view.test_pass {
        if let Some(c) = view.exit_code {
            if c != 0 {
                return Classification {
                    class: FailureClass::TestFail,
                    reason: "rule 7: nonzero exit, tests failed".to_string(),
                    evidence: vec![format!("exit_code={}", c), "test_pass=false".to_string()],
                };
            }
        }
    }

    // Rule 8
    let collect_ev = collect_matching_lines(&view.test_tail, &["collect failed"]);
    if !collect_ev.is_empty() {
        return Classification {
            class: FailureClass::CollectFail,
            reason: "rule 8: collect failed".to_string(),
            evidence: collect_ev,
        };
    }

    // Rule 9
    Classification {
        class: FailureClass::Unknown,
        reason: "rule 9: unclassified".to_string(),
        evidence: Vec::new(),
    }
}

pub fn verifier_reject_is_substantive(reasons: &[String]) -> bool {
    const PREFIXES: [&str; 6] = [
        "SIGNATURE_INVALID",
        "TEST_EXIT_MISMATCH",
        "EVIDENCE_MISSING",
        "SELF_SIGNED",
        "COMMIT_NOT_FOUND",
        "CLAIM_BOUNDARY_UNKNOWN",
    ];
    reasons.iter().any(|r| PREFIXES.iter().any(|p| r.starts_with(p)))
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReceiptReaderData {
    pub json: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReceiptReader;

impl Organelle for ReceiptReader {
    fn name(&self) -> &str {
        "receipt-reader"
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
        vec![TypeRef::new(Layer::Global, "ReceiptReader")]
    }
    fn execute(&self, inputs: &[TypedValue]) -> Result<Vec<TypedValue>, OrganelleError> {
        let text = inputs
            .get(0)
            .and_then(|v| v.data.as_str())
            .ok_or_else(|| OrganelleError::ExecutionFailed("expected string input".into()))?;

        let req: serde_json::Value = serde_json::from_str(text)
            .map_err(|e| OrganelleError::ExecutionFailed(format!("invalid request JSON: {}", e)))?;

        let op = req
            .get("op")
            .and_then(|v| v.as_str())
            .ok_or_else(|| OrganelleError::ExecutionFailed("missing op".into()))?;

        let json_out = match op {
            "classify" => {
                let receipt_json = req
                    .get("receipt_json")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| OrganelleError::ExecutionFailed("missing receipt_json".into()))?;
                let view = parse_receipt(receipt_json)
                    .map_err(|e| OrganelleError::ExecutionFailed(format!("parse error: {}", e)))?;
                let cls = classify(&view);
                serde_json::to_string(&cls)
                    .map_err(|e| OrganelleError::ExecutionFailed(format!("serialize error: {}", e)))?
            }
            "verifier" => {
                let reasons_val = req
                    .get("reasons")
                    .ok_or_else(|| OrganelleError::ExecutionFailed("missing reasons".into()))?;
                let reasons: Vec<String> = serde_json::from_value(reasons_val.clone())
                    .map_err(|e| OrganelleError::ExecutionFailed(format!("reasons must be string array: {}", e)))?;
                let substantive = verifier_reject_is_substantive(&reasons);
                serde_json::json!({ "substantive": substantive }).to_string()
            }
            other => {
                return Err(OrganelleError::ExecutionFailed(format!("unknown op: {}", other)));
            }
        };

        Ok(vec![TypedValue::new(
            TypeRef::new(Layer::Global, "ReceiptReader"),
            serde_json::json!(json_out),
        )])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn receipt_json() -> String {
        serde_json::json!({
            "unit_id": "u1",
            "provider": "deepseek",
            "valence": "Negative",
            "test_pass": false,
            "exit_code": 1,
            "timed_out": false,
            "repair_attempts": 1,
            "elapsed_secs": 12.5,
            "test_tail": ["test result: FAILED. 0 passed; 2 failed"]
        })
        .to_string()
    }

    fn view_with(tail: Vec<&str>, timed_out: bool, typedness: Option<&str>, test_pass: bool, exit_code: Option<i64>) -> ReceiptView {
        ReceiptView {
            unit_id: "u1".to_string(),
            provider: "deepseek".to_string(),
            valence: "Negative".to_string(),
            test_pass,
            exit_code,
            timed_out,
            repair_attempts: 1,
            elapsed_secs: 12.5,
            typedness: typedness.map(|s| s.to_string()),
            test_tail: tail.into_iter().map(|s| s.to_string()).collect(),
            test_tail_first: Vec::new(),
        }
    }

    #[test]
    fn classify_timeout() {
        let v = view_with(
            vec!["sqlite error: disk I/O error at fixture setup"],
            true,
            None,
            false,
            Some(1),
        );
        let c = classify(&v);
        assert_eq!(c.class, FailureClass::Timeout);
        assert_eq!(c.reason, "rule 1: timed_out");
    }

    #[test]
    fn classify_environment_io() {
        let v = view_with(
            vec!["sqlite error: disk I/O error at fixture setup"],
            false,
            None,
            false,
            Some(1),
        );
        let c = classify(&v);
        assert_eq!(c.class, FailureClass::EnvironmentIo);
        assert_eq!(c.reason, "rule 2: environment-io signal in tail");
        assert_eq!(c.evidence, vec!["sqlite error: disk I/O error at fixture setup".to_string()]);
    }

    #[test]
    fn classify_generate_fail() {
        let v = view_with(
            vec!["generate failed: AdapterError: 410 Gone"],
            false,
            None,
            false,
            Some(1),
        );
        let c = classify(&v);
        assert_eq!(c.class, FailureClass::GenerateFail);
        assert_eq!(c.reason, "rule 3: generate failed");
    }

    #[test]
    fn classify_typedness_fail() {
        let v = view_with(
            vec![],
            false,
            Some("failed: typedness check failed: no TypedOrganelle impl"),
            false,
            Some(1),
        );
        let c = classify(&v);
        assert_eq!(c.class, FailureClass::TypednessFail);
        assert_eq!(c.reason, "rule 4: typedness failed");
    }

    #[test]
    fn classify_scope_reject() {
        let v = view_with(
            vec!["scope-enforced write rejected: escapes worktree"],
            false,
            None,
            false,
            Some(1),
        );
        let c = classify(&v);
        assert_eq!(c.class, FailureClass::ScopeReject);
        assert_eq!(c.reason, "rule 5: scope reject");
    }

    #[test]
    fn classify_crate_setup_fail() {
        let v = view_with(
            vec!["crate setup failed: bad dep"],
            false,
            None,
            false,
            Some(1),
        );
        let c = classify(&v);
        assert_eq!(c.class, FailureClass::CrateSetupFail);
        assert_eq!(c.reason, "rule 6: crate setup failed");
    }

    #[test]
    fn classify_test_fail() {
        let v = parse_receipt(&receipt_json()).unwrap();
        let c = classify(&v);
        assert_eq!(c.class, FailureClass::TestFail);
        assert_eq!(c.reason, "rule 7: nonzero exit, tests failed");
    }

    #[test]
    fn classify_exit_zero_not_testfail() {
        let v = view_with(vec![], false, None, false, Some(0));
        let c = classify(&v);
        assert_eq!(c.class, FailureClass::Unknown);
        assert_ne!(c.class, FailureClass::TestFail);
    }

    #[test]
    fn classify_unknown() {
        let v = view_with(vec![], false, None, true, None);
        let c = classify(&v);
        assert_eq!(c.class, FailureClass::Unknown);
        assert_eq!(c.reason, "rule 9: unclassified");
    }

    #[test]
    fn parse_missing_field_errors() {
        let json = serde_json::json!({
            "unit_id": "u1",
            "provider": "deepseek",
            "test_pass": false
        })
        .to_string();
        match parse_receipt(&json) {
            Err(ReceiptError::MissingField(f)) => assert_eq!(f, "valence"),
            other => panic!("expected MissingField(valence), got {:?}", other),
        }
    }

    #[test]
    fn parse_wrong_type_errors() {
        let json = serde_json::json!({
            "unit_id": "u1",
            "provider": "deepseek",
            "valence": "Negative",
            "test_pass": "yes"
        })
        .to_string();
        match parse_receipt(&json) {
            Err(ReceiptError::WrongType(f)) => assert_eq!(f, "test_pass"),
            other => panic!("expected WrongType(test_pass), got {:?}", other),
        }
    }

    #[test]
    fn verifier_substantive_reasons() {
        assert!(verifier_reject_is_substantive(&["TEST_EXIT_MISMATCH: x".to_string()]));
        assert!(!verifier_reject_is_substantive(&["COMMIT_UNATTESTED: x".to_string()]));
        assert!(!verifier_reject_is_substantive(&["TEST_UNATTESTED: x".to_string()]));
        assert!(!verifier_reject_is_substantive(&[]));
        assert!(verifier_reject_is_substantive(&["SIGNATURE_INVALID".to_string()]));
    }

    #[test]
    fn membrane_smoke() {
        let o = ReceiptReader;
        assert_eq!(o.name(), "receipt-reader");
        assert_eq!(o.layer(), Layer::Global);
        assert_eq!(o.mutation_class(), MutationClass::ReadOnly);
        let ins = o.inputs();
        assert_eq!(ins.len(), 1);
        assert_eq!(ins[0].name, "Text");
        let outs = o.outputs();
        assert_eq!(outs.len(), 1);
        assert_eq!(outs[0].name, "ReceiptReader");

        let req = serde_json::json!({
            "op": "classify",
            "receipt_json": receipt_json()
        })
        .to_string();
        let input = TypedValue::new(TypeRef::new(Layer::Global, "Text"), serde_json::json!(req));
        let out = o.execute(&[input]).unwrap();
        assert_eq!(out.len(), 1);
        let s = out[0].data.as_str().unwrap();
        let cls: Classification = serde_json::from_str(s).unwrap();
        assert_eq!(cls.class, FailureClass::TestFail);
    }
}