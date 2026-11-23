//! M1: canonical receipt hashing (LCJ-1 over the receipt payload).
//! Fixes D5: the old code hashed raw receipt file bytes, so a
//! re-serialization (different whitespace) changed the hash.

use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

const HEX: &[u8; 16] = b"0123456789abcdef";

/// LCJ-1 canonical JSON: keys sorted by UTF-8 byte order recursively,
/// compact separators, UTF-8 raw, floats rejected, integers i64 range.
/// (Vendored semantics from proof-ledger canon.rs — this crate has no
/// path dep to proof-ledger.)
pub fn canonical(v: &Value) -> Result<String, String> {
    if !v.is_object() {
        return Err("canonical: top-level must be an object".to_string());
    }
    let canonical_val = canonical_value(v)?;
    serde_json::to_string(&canonical_val)
        .map_err(|e| format!("canonical: serialize error: {}", e))
}

fn canonical_value(v: &Value) -> Result<Value, String> {
    match v {
        Value::Object(m) => {
            let mut sorted = Map::new();
            for (k, val) in m {
                sorted.insert(k.clone(), canonical_value(val)?);
            }
            Ok(Value::Object(sorted))
        }
        Value::Array(a) => {
            let mut out = Vec::with_capacity(a.len());
            for x in a {
                out.push(canonical_value(x)?);
            }
            Ok(Value::Array(out))
        }
        Value::Number(n) => {
            if n.is_f64() {
                Err("canonical: floats are not permitted".to_string())
            } else if n.as_i64().is_none() {
                Err("canonical: integer outside i64 interop range".to_string())
            } else {
                Ok(v.clone())
            }
        }
        _ => Ok(v.clone()),
    }
}

/// Project a parsed receipt into a canonicalizable payload: top-level
/// `elapsed_secs` (f64) becomes `elapsed_ms` (u64, (x * 1000.0).round();
/// x must be finite and >= 0 and x * 1000.0 <= u64::MAX as f64, else Err);
/// an integer elapsed_secs is multiplied by 1000 (checked); ANY other
/// float anywhere is a hard error naming the field path (dotted with [i]
/// for array indices).
pub fn project_receipt(receipt: &Value) -> Result<Value, String> {
    let obj = receipt
        .as_object()
        .ok_or_else(|| "project_receipt: receipt must be an object".to_string())?;
    let mut new_map = Map::with_capacity(obj.len());

    for (k, v) in obj {
        if k == "elapsed_secs" {
            let ms = match v {
                Value::Number(n) => {
                    if n.is_f64() {
                        let f = n.as_f64().ok_or_else(|| {
                            "project_receipt: elapsed_secs f64 conversion failed".to_string()
                        })?;
                        if !f.is_finite() || f < 0.0 {
                            return Err(
                                "project_receipt: elapsed_secs must be finite and >= 0"
                                    .to_string(),
                            );
                        }
                        let scaled = (f * 1000.0).round();
                        if scaled > u64::MAX as f64 {
                            return Err(
                                "project_receipt: elapsed_secs overflows u64 milliseconds"
                                    .to_string(),
                            );
                        }
                        scaled as u64
                    } else if let Some(i) = n.as_i64() {
                        if i < 0 {
                            return Err(
                                "project_receipt: elapsed_secs must be >= 0".to_string()
                            );
                        }
                        (i as u64).checked_mul(1000).ok_or_else(|| {
                            "project_receipt: elapsed_secs overflows u64 milliseconds"
                                .to_string()
                        })?
                    } else if let Some(u) = n.as_u64() {
                        u.checked_mul(1000).ok_or_else(|| {
                            "project_receipt: elapsed_secs overflows u64 milliseconds"
                                .to_string()
                        })?
                    } else {
                        return Err(
                            "project_receipt: elapsed_secs integer outside range".to_string()
                        );
                    }
                }
                _ => {
                    return Err(
                        "project_receipt: elapsed_secs must be a number".to_string()
                    )
                }
            };
            new_map.insert(
                "elapsed_ms".to_string(),
                Value::Number(serde_json::Number::from(ms)),
            );
        } else {
            new_map.insert(k.clone(), project_value(v, k)?);
        }
    }

    Ok(Value::Object(new_map))
}

fn project_value(v: &Value, path: &str) -> Result<Value, String> {
    match v {
        Value::Object(map) => {
            let mut new_map = Map::with_capacity(map.len());
            for (k, v) in map {
                let new_path = format!("{}.{}", path, k);
                new_map.insert(k.clone(), project_value(v, &new_path)?);
            }
            Ok(Value::Object(new_map))
        }
        Value::Array(arr) => {
            let mut new_arr = Vec::with_capacity(arr.len());
            for (i, v) in arr.iter().enumerate() {
                let new_path = format!("{}[{}]", path, i);
                new_arr.push(project_value(v, &new_path)?);
            }
            Ok(Value::Array(new_arr))
        }
        Value::Number(n) => {
            if n.is_f64() {
                Err(format!("project_receipt: float not permitted at {}", path))
            } else {
                Ok(v.clone())
            }
        }
        _ => Ok(v.clone()),
    }
}

/// sha256 hex of the LCJ-1 canonical bytes of the projected receipt
/// payload. Parse errors, float violations, and non-object receipts
/// are Err with a message naming the problem.
pub fn canonical_receipt_hash(receipt_bytes: &[u8]) -> Result<String, String> {
    let receipt: Value = serde_json::from_slice(receipt_bytes)
        .map_err(|e| format!("canonical_receipt_hash: json parse error: {}", e))?;

    if !receipt.is_object() {
        return Err("canonical_receipt_hash: top-level must be an object".to_string());
    }

    let projected = project_receipt(&receipt)?;
    let canonical_str = canonical(&projected)?;

    let mut hasher = Sha256::new();
    hasher.update(canonical_str.as_bytes());
    let hash = hasher.finalize();

    let mut hex_str = String::with_capacity(64);
    for byte in hash {
        hex_str.push(HEX[(byte >> 4) as usize] as char);
        hex_str.push(HEX[(byte & 0xF) as usize] as char);
    }
    Ok(hex_str)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn m1_projection_vector() {
        let compact = r#"{"unit_id":"u1","provider":"deepseek","valence":"Positive","test_pass":true,"elapsed_secs":286.549,"repair_attempts":0,"input_hash":"af0a8937516789f6db7523aaf48cdcb064c0f8679fdc73e19071bf4c288eefc9","artifacts":[{"path":"src/lib.rs","sha256":"7e7e0f3a50756851cb4070863776a64433b64ed4db3bf78ec8fdb0091d9e3c79"}]}"#;
        let hash = canonical_receipt_hash(compact.as_bytes()).expect("hash failed");
        assert_eq!(
            hash,
            "71120406187d970338564ac7862a3669b8a086aaee99f2fdc81a70966ebb64a6"
        );
    }

    #[test]
    fn whitespace_insensitive() {
        let compact = r#"{"unit_id":"u1","provider":"deepseek","valence":"Positive","test_pass":true,"elapsed_secs":286.549,"repair_attempts":0,"input_hash":"af0a8937516789f6db7523aaf48cdcb064c0f8679fdc73e19071bf4c288eefc9","artifacts":[{"path":"src/lib.rs","sha256":"7e7e0f3a50756851cb4070863776a64433b64ed4db3bf78ec8fdb0091d9e3c79"}]}"#;
        let parsed: Value = serde_json::from_str(compact).expect("parse");
        let pretty = serde_json::to_string_pretty(&parsed).expect("pretty");

        let hash_compact = canonical_receipt_hash(compact.as_bytes()).expect("compact hash");
        let hash_pretty = canonical_receipt_hash(pretty.as_bytes()).expect("pretty hash");

        assert_eq!(hash_compact, hash_pretty);
    }

    #[test]
    fn other_float_rejected() {
        let receipt = r#"{"unit_id":"u1","elapsed_secs":1.0,"score":0.5}"#;
        let err = canonical_receipt_hash(receipt.as_bytes()).expect_err("should error");
        assert!(err.contains("score"), "error should mention 'score': {}", err);
    }

    #[test]
    fn elapsed_rounding() {
        // 1.0005 -> 1001
        let v1: Value = serde_json::from_str(r#"{"elapsed_secs":1.0005}"#).unwrap();
        let p1 = project_receipt(&v1).expect("project 1.0005");
        assert_eq!(p1["elapsed_ms"], 1001);
        assert!(p1.get("elapsed_secs").is_none());

        // integer 3 -> 3000
        let v2: Value = serde_json::from_str(r#"{"elapsed_secs":3}"#).unwrap();
        let p2 = project_receipt(&v2).expect("project 3");
        assert_eq!(p2["elapsed_ms"], 3000);

        // -1.0 -> Err
        let v3: Value = serde_json::from_str(r#"{"elapsed_secs":-1.0}"#).unwrap();
        let err = project_receipt(&v3).expect_err("should error");
        assert!(err.contains(">= 0"), "error: {}", err);
    }

    #[test]
    fn bad_json_rejected() {
        // not json
        let err = canonical_receipt_hash(b"not json").expect_err("should error");
        assert!(err.contains("json parse error"), "error: {}", err);

        // non-object (array)
        let err = canonical_receipt_hash(b"[1,2]").expect_err("should error");
        assert!(
            err.contains("top-level must be an object"),
            "error: {}",
            err
        );
    }
}
