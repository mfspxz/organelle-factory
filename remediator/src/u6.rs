use organelle_core::{Layer, MutationClass, Organelle, OrganelleError, TypeRef, TypedValue};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Envelope {
    pub env: String,
    pub ts: String,
    pub actor: String,
    pub claim_id: String,
    pub status: String,
    pub payload: serde_json::Value,
    pub payload_hash: String,
    pub prev_hash: String,
    pub seal: String,
    pub sig: String,
}

#[derive(Debug, thiserror::Error)]
pub enum EnvelopeError {
    #[error("bad status {0:?}: want claimed|established|authorized")]
    BadStatus(String),
    #[error("empty actor")]
    EmptyActor,
    #[error("empty claim_id")]
    EmptyClaimId,
    #[error("payload must be a JSON object")]
    NonObjectPayload,
    #[error("payload_hash mismatch")]
    PayloadHashMismatch,
    #[error("sig mismatch — envelope NOT sealed by the authority key")]
    SigMismatch,
    #[error("malformed sig (want \"ALG:hex\")")]
    MalformedSig,
    #[error("unsupported sig alg {0:?} (only HS256)")]
    UnsupportedAlg(String),
    #[error("seal mismatch")]
    SealMismatch,
    #[error("wrong env {0:?}: want lucidota-receipt/1")]
    WrongEnv(String),
    #[error("chain break at index {0}: prev_hash != previous seal")]
    ChainBreak(usize),
    #[error("first envelope prev_hash must be GENESIS")]
    NotGenesis,
    #[error("canonicalization failed: {0}")]
    Canon(String),
}

pub const ENV_NAME: &str = "lucidota-receipt/1";

fn escape_string(s: &str, out: &mut String) {
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\u{08}' => out.push_str("\\b"),
            '\u{09}' => out.push_str("\\t"),
            '\u{0A}' => out.push_str("\\n"),
            '\u{0C}' => out.push_str("\\f"),
            '\u{0D}' => out.push_str("\\r"),
            c if (c as u32) < 0x20 => {
                let v = c as u32;
                out.push_str(&format!("\\u{:04x}", v));
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

fn canonical_into(value: &serde_json::Value, out: &mut String) -> Result<(), EnvelopeError> {
    match value {
        serde_json::Value::Null => out.push_str("null"),
        serde_json::Value::Bool(b) => {
            if *b {
                out.push_str("true");
            } else {
                out.push_str("false");
            }
        }
        serde_json::Value::Number(n) => {
            if n.is_f64() {
                return Err(EnvelopeError::Canon(format!(
                    "float not allowed in canonical JSON: {}",
                    n
                )));
            }
            if let Some(i) = n.as_i64() {
                out.push_str(&i.to_string());
            } else if let Some(u) = n.as_u64() {
                if u > i64::MAX as u64 {
                    return Err(EnvelopeError::Canon(format!(
                        "integer out of i64 range: {}",
                        u
                    )));
                }
                out.push_str(&u.to_string());
            } else {
                return Err(EnvelopeError::Canon(format!(
                    "unrepresentable number: {}",
                    n
                )));
            }
        }
        serde_json::Value::String(s) => escape_string(s, out),
        serde_json::Value::Array(arr) => {
            out.push('[');
            for (i, v) in arr.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                canonical_into(v, out)?;
            }
            out.push(']');
        }
        serde_json::Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort_by(|a, b| a.as_bytes().cmp(b.as_bytes()));
            out.push('{');
            for (i, k) in keys.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                escape_string(k, out);
                out.push(':');
                canonical_into(&map[*k], out)?;
            }
            out.push('}');
        }
    }
    Ok(())
}

pub fn canonical(value: &serde_json::Value) -> Result<String, EnvelopeError> {
    let mut out = String::new();
    canonical_into(value, &mut out)?;
    Ok(out)
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    let digest = hasher.finalize();
    let mut s = String::with_capacity(64);
    for b in digest.iter() {
        s.push_str(&format!("{:02x}", b));
    }
    s
}

pub fn canonical_id(value: &serde_json::Value) -> Result<String, EnvelopeError> {
    let c = canonical(value)?;
    Ok(sha256_hex(c.as_bytes()))
}

pub fn hmac_sha256(key: &[u8], msg: &[u8]) -> [u8; 32] {
    const BLOCK: usize = 64;
    let mut k = [0u8; BLOCK];
    if key.len() > BLOCK {
        let mut h = Sha256::new();
        h.update(key);
        let d = h.finalize();
        k[..32].copy_from_slice(&d);
    } else {
        k[..key.len()].copy_from_slice(key);
    }
    let mut ipad = [0u8; BLOCK];
    let mut opad = [0u8; BLOCK];
    for i in 0..BLOCK {
        ipad[i] = k[i] ^ 0x36;
        opad[i] = k[i] ^ 0x5c;
    }
    let mut inner = Sha256::new();
    inner.update(&ipad);
    inner.update(msg);
    let inner_digest = inner.finalize();
    let mut outer = Sha256::new();
    outer.update(&opad);
    outer.update(&inner_digest);
    let out = outer.finalize();
    let mut result = [0u8; 32];
    result.copy_from_slice(&out);
    result
}

fn hex_encode(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes.iter() {
        s.push_str(&format!("{:02x}", b));
    }
    s
}

fn sig_input_value(
    ts: &str,
    actor: &str,
    claim_id: &str,
    status: &str,
    payload: &serde_json::Value,
    payload_hash: &str,
    prev_hash: &str,
) -> serde_json::Value {
    serde_json::json!({
        "env": ENV_NAME,
        "ts": ts,
        "actor": actor,
        "claim_id": claim_id,
        "status": status,
        "payload": payload,
        "payload_hash": payload_hash,
        "prev_hash": prev_hash,
    })
}

fn seal_input_value(env: &Envelope) -> serde_json::Value {
    serde_json::json!({
        "env": env.env,
        "ts": env.ts,
        "actor": env.actor,
        "claim_id": env.claim_id,
        "status": env.status,
        "payload": env.payload,
        "payload_hash": env.payload_hash,
        "prev_hash": env.prev_hash,
        "sig": env.sig,
    })
}

pub fn wrap(
    actor: &str,
    claim_id: &str,
    status: &str,
    payload: &serde_json::Value,
    prev_hash: &str,
    ts: &str,
    key: &[u8],
) -> Result<Envelope, EnvelopeError> {
    if actor.is_empty() {
        return Err(EnvelopeError::EmptyActor);
    }
    if claim_id.is_empty() {
        return Err(EnvelopeError::EmptyClaimId);
    }
    if !matches!(status, "claimed" | "established" | "authorized") {
        return Err(EnvelopeError::BadStatus(status.to_string()));
    }
    if !payload.is_object() {
        return Err(EnvelopeError::NonObjectPayload);
    }
    let payload_hash = sha256_hex(canonical(payload)?.as_bytes());
    let sig_input = sig_input_value(ts, actor, claim_id, status, payload, &payload_hash, prev_hash);
    let sig_canon = canonical(&sig_input)?;
    let mac = hmac_sha256(key, sig_canon.as_bytes());
    let sig = format!("HS256:{}", hex_encode(&mac));

    let mut env = Envelope {
        env: ENV_NAME.to_string(),
        ts: ts.to_string(),
        actor: actor.to_string(),
        claim_id: claim_id.to_string(),
        status: status.to_string(),
        payload: payload.clone(),
        payload_hash,
        prev_hash: prev_hash.to_string(),
        seal: String::new(),
        sig,
    };
    let seal_input = seal_input_value(&env);
    let seal_canon = canonical(&seal_input)?;
    env.seal = sha256_hex(seal_canon.as_bytes());
    Ok(env)
}

fn parse_sig(sig: &str) -> Result<Vec<u8>, EnvelopeError> {
    let idx = sig.find(':').ok_or(EnvelopeError::MalformedSig)?;
    let alg = &sig[..idx];
    let hexpart = &sig[idx + 1..];
    if alg != "HS256" {
        return Err(EnvelopeError::UnsupportedAlg(alg.to_string()));
    }
    if hexpart.len() % 2 != 0 {
        return Err(EnvelopeError::MalformedSig);
    }
    let mut bytes = Vec::with_capacity(hexpart.len() / 2);
    let hb = hexpart.as_bytes();
    let mut i = 0;
    while i < hb.len() {
        let hi = hex_val(hb[i]).ok_or(EnvelopeError::MalformedSig)?;
        let lo = hex_val(hb[i + 1]).ok_or(EnvelopeError::MalformedSig)?;
        bytes.push((hi << 4) | lo);
        i += 2;
    }
    Ok(bytes)
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

pub fn verify(env: &Envelope, key: &[u8]) -> Result<(), EnvelopeError> {
    if env.env != ENV_NAME {
        return Err(EnvelopeError::WrongEnv(env.env.clone()));
    }
    if !env.payload.is_object() {
        return Err(EnvelopeError::NonObjectPayload);
    }
    let recomputed_payload_hash = sha256_hex(canonical(&env.payload)?.as_bytes());
    if recomputed_payload_hash != env.payload_hash {
        return Err(EnvelopeError::PayloadHashMismatch);
    }
    let sig_bytes = parse_sig(&env.sig)?;
    let sig_input = sig_input_value(
        &env.ts,
        &env.actor,
        &env.claim_id,
        &env.status,
        &env.payload,
        &env.payload_hash,
        &env.prev_hash,
    );
    let sig_canon = canonical(&sig_input)?;
    let expected_mac = hmac_sha256(key, sig_canon.as_bytes());
    if expected_mac.as_slice() != sig_bytes.as_slice() {
        return Err(EnvelopeError::SigMismatch);
    }
    let seal_input = seal_input_value(env);
    let seal_canon = canonical(&seal_input)?;
    let expected_seal = sha256_hex(seal_canon.as_bytes());
    if expected_seal != env.seal {
        return Err(EnvelopeError::SealMismatch);
    }
    Ok(())
}

pub fn verify_chain(envs: &[Envelope], key: &[u8]) -> Result<(), EnvelopeError> {
    if envs.is_empty() {
        return Ok(());
    }
    for e in envs {
        verify(e, key)?;
    }
    if envs[0].prev_hash != "GENESIS" {
        return Err(EnvelopeError::NotGenesis);
    }
    for i in 1..envs.len() {
        if envs[i].prev_hash != envs[i - 1].seal {
            return Err(EnvelopeError::ChainBreak(i));
        }
    }
    Ok(())
}

pub fn outbox_line(id: &str, ts: &str, kind: &str, exit_code: i64, output: &str) -> String {
    let id_v = serde_json::json!(id);
    let ts_v = serde_json::json!(ts);
    let watch_v = serde_json::json!("factory-remediator");
    let kind_v = serde_json::json!(kind);
    let exit_v = serde_json::json!(exit_code);
    let output_v = serde_json::json!(output);
    format!(
        "{{\"id\":{},\"ts\":{},\"watch_id\":{},\"kind\":{},\"exit\":{},\"output\":{}}}",
        id_v, ts_v, watch_v, kind_v, exit_v, output_v
    )
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReceiptSealData {
    pub envelope_json: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReceiptSeal;

fn decode_hex(s: &str) -> Result<Vec<u8>, OrganelleError> {
    if s.len() % 2 != 0 {
        return Err(OrganelleError::ExecutionFailed("bad hex length".into()));
    }
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len() / 2);
    let mut i = 0;
    while i < b.len() {
        let hi = hex_val(b[i])
            .ok_or_else(|| OrganelleError::ExecutionFailed("bad hex".into()))?;
        let lo = hex_val(b[i + 1])
            .ok_or_else(|| OrganelleError::ExecutionFailed("bad hex".into()))?;
        out.push((hi << 4) | lo);
        i += 2;
    }
    Ok(out)
}

impl Organelle for ReceiptSeal {
    fn name(&self) -> &str {
        "receipt-seal"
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
        vec![TypeRef::new(Layer::Global, "ReceiptSeal")]
    }
    fn execute(&self, inputs: &[TypedValue]) -> Result<Vec<TypedValue>, OrganelleError> {
        let text = inputs
            .get(0)
            .and_then(|v| v.data.as_str())
            .ok_or_else(|| OrganelleError::ExecutionFailed("expected string input".into()))?;
        let req: serde_json::Value = serde_json::from_str(text)
            .map_err(|e| OrganelleError::ExecutionFailed(format!("bad json: {}", e)))?;
        let op = req
            .get("op")
            .and_then(|v| v.as_str())
            .ok_or_else(|| OrganelleError::ExecutionFailed("missing op".into()))?;
        let envelope_json = match op {
            "wrap" => {
                let actor = req
                    .get("actor")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| OrganelleError::ExecutionFailed("missing actor".into()))?;
                let claim_id = req
                    .get("claim_id")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| OrganelleError::ExecutionFailed("missing claim_id".into()))?;
                let status = req
                    .get("status")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| OrganelleError::ExecutionFailed("missing status".into()))?;
                let payload = req
                    .get("payload")
                    .ok_or_else(|| OrganelleError::ExecutionFailed("missing payload".into()))?;
                let prev_hash = req
                    .get("prev_hash")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| OrganelleError::ExecutionFailed("missing prev_hash".into()))?;
                let ts = req
                    .get("ts")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| OrganelleError::ExecutionFailed("missing ts".into()))?;
                let key_hex = req
                    .get("key_hex")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| OrganelleError::ExecutionFailed("missing key_hex".into()))?;
                let key = decode_hex(key_hex)?;
                let env = wrap(actor, claim_id, status, payload, prev_hash, ts, &key)
                    .map_err(|e| OrganelleError::ExecutionFailed(e.to_string()))?;
                serde_json::to_string(&env)
                    .map_err(|e| OrganelleError::ExecutionFailed(e.to_string()))?
            }
            "verify" => {
                let env_val = req
                    .get("envelope")
                    .ok_or_else(|| OrganelleError::ExecutionFailed("missing envelope".into()))?;
                let env: Envelope = serde_json::from_value(env_val.clone())
                    .map_err(|e| OrganelleError::ExecutionFailed(e.to_string()))?;
                let key_hex = req
                    .get("key_hex")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| OrganelleError::ExecutionFailed("missing key_hex".into()))?;
                let key = decode_hex(key_hex)?;
                verify(&env, &key)
                    .map_err(|e| OrganelleError::ExecutionFailed(e.to_string()))?;
                "{\"ok\":true}".to_string()
            }
            "outbox" => {
                let id = req
                    .get("id")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| OrganelleError::ExecutionFailed("missing id".into()))?;
                let ts = req
                    .get("ts")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| OrganelleError::ExecutionFailed("missing ts".into()))?;
                let kind = req
                    .get("kind")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| OrganelleError::ExecutionFailed("missing kind".into()))?;
                let exit_code = req
                    .get("exit_code")
                    .and_then(|v| v.as_i64())
                    .ok_or_else(|| OrganelleError::ExecutionFailed("missing exit_code".into()))?;
                let output = req
                    .get("output")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| OrganelleError::ExecutionFailed("missing output".into()))?;
                outbox_line(id, ts, kind, exit_code, output)
            }
            other => {
                return Err(OrganelleError::ExecutionFailed(format!(
                    "unknown op: {}",
                    other
                )))
            }
        };
        let data = ReceiptSealData { envelope_json };
        let out_val = serde_json::to_value(&data)
            .map_err(|e| OrganelleError::ExecutionFailed(e.to_string()))?;
        Ok(vec![TypedValue::new(
            TypeRef::new(Layer::Global, "ReceiptSeal"),
            out_val,
        )])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TEST_KEY: [u8; 32] = [0x5a; 32];

    fn hex_to_bytes(s: &str) -> Vec<u8> {
        let mut out = Vec::new();
        let b = s.as_bytes();
        let mut i = 0;
        while i < b.len() {
            let hi = hex_val(b[i]).unwrap();
            let lo = hex_val(b[i + 1]).unwrap();
            out.push((hi << 4) | lo);
            i += 2;
        }
        out
    }

    #[test]
    fn hmac_rfc4231_case2() {
        let mac = hmac_sha256(b"Jefe", b"what do ya want for nothing?");
        assert_eq!(
            hex_encode(&mac),
            "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
        );
    }

    #[test]
    fn fixture_basic_claimed_matches_reference() {
        let payload = serde_json::json!({"kind":"assertion"});
        let env = wrap(
            "luci",
            "c1",
            "claimed",
            &payload,
            "GENESIS",
            "2026-10-08T19:00:00Z",
            &TEST_KEY,
        )
        .unwrap();
        assert_eq!(
            env.payload_hash,
            "69643f1f5d048d28fd8eae8b09487a3131e67b42061254a37abd941941ea511b"
        );
        assert_eq!(
            env.sig,
            "HS256:ce8e28849c4873f96d9e323fa08e08a02548844e51cc7c46d167f2656b2ae695"
        );
        assert_eq!(
            env.seal,
            "6c758ed9ce3cf66ab917e9efc860aae1f10b35e053e5281dd99f4f7073a778d0"
        );
        verify(&env, &TEST_KEY).unwrap();
    }

    #[test]
    fn canonical_id_known() {
        assert_eq!(
            canonical_id(&serde_json::json!({"a":1})).unwrap(),
            "015abd7f5cc57a2dd94b7590f04ad8084273905ee33ec5cebeae62276a97f862"
        );
        assert_eq!(
            canonical_id(&serde_json::json!({"b":1,"a":{"d":4,"c":3}})).unwrap(),
            "943d56ce0b02b80a8afcd12d849426226b68f2d8cd2840af8f6f93067f14c360"
        );
    }

    #[test]
    fn wrap_verify_roundtrip() {
        let payload = serde_json::json!({"kind":"test","n":1});
        for status in ["claimed", "established", "authorized"] {
            let env = wrap(
                "actor",
                "cid",
                status,
                &payload,
                "GENESIS",
                "2026-10-08T19:00:00Z",
                &TEST_KEY,
            )
            .unwrap();
            verify(&env, &TEST_KEY).unwrap();
        }
    }

    #[test]
    fn wrap_verify_with_integers() {
        let payload = serde_json::json!({"big":9223372036854775807i64,"n":-5,"z":0});
        let env = wrap(
            "actor",
            "cid",
            "claimed",
            &payload,
            "GENESIS",
            "2026-10-08T19:00:00Z",
            &TEST_KEY,
        )
        .unwrap();
        assert_eq!(
            env.payload_hash,
            "1577551f8a9b35014987a7968858fe22cf2324cf641efb23dd74ff90e0c45a0e"
        );
        verify(&env, &TEST_KEY).unwrap();
    }

    #[test]
    fn control_char_escaped() {
        let payload = serde_json::json!({"s":"a\u{0001}b"});
        let env = wrap(
            "actor",
            "cid",
            "claimed",
            &payload,
            "GENESIS",
            "2026-10-08T19:00:00Z",
            &TEST_KEY,
        )
        .unwrap();
        assert_eq!(
            env.payload_hash,
            "ca2a35d23e9b2481bce2117658dc8005af7911b8fc7faee40c09729c85a01bd7"
        );
        verify(&env, &TEST_KEY).unwrap();
    }

    #[test]
    fn tamper_payload_rejected() {
        let payload = serde_json::json!({"kind":"assertion"});
        let mut env = wrap(
            "luci",
            "c1",
            "claimed",
            &payload,
            "GENESIS",
            "2026-10-08T19:00:00Z",
            &TEST_KEY,
        )
        .unwrap();
        env.payload = serde_json::json!({"kind":"tampered"});
        match verify(&env, &TEST_KEY) {
            Err(EnvelopeError::PayloadHashMismatch) => {}
            other => panic!("expected PayloadHashMismatch, got {:?}", other),
        }
    }

    #[test]
    fn tamper_sig_rejected() {
        let payload = serde_json::json!({"kind":"assertion"});
        let mut env = wrap(
            "luci",
            "c1",
            "claimed",
            &payload,
            "GENESIS",
            "2026-10-08T19:00:00Z",
            &TEST_KEY,
        )
        .unwrap();
        let mut chars: Vec<char> = env.sig.chars().collect();
        let last = chars.len() - 1;
        chars[last] = if chars[last] == '0' { '1' } else { '0' };
        env.sig = chars.into_iter().collect();
        match verify(&env, &TEST_KEY) {
            Err(EnvelopeError::SigMismatch) => {}
            other => panic!("expected SigMismatch, got {:?}", other),
        }
    }

    #[test]
    fn tamper_seal_rejected() {
        let payload = serde_json::json!({"kind":"assertion"});
        let mut env = wrap(
            "luci",
            "c1",
            "claimed",
            &payload,
            "GENESIS",
            "2026-10-08T19:00:00Z",
            &TEST_KEY,
        )
        .unwrap();
        let mut chars: Vec<char> = env.seal.chars().collect();
        let last = chars.len() - 1;
        chars[last] = if chars[last] == '0' { '1' } else { '0' };
        env.seal = chars.into_iter().collect();
        match verify(&env, &TEST_KEY) {
            Err(EnvelopeError::SealMismatch) => {}
            other => panic!("expected SealMismatch, got {:?}", other),
        }
    }

    #[test]
    fn chain_of_three_verifies() {
        let payload = serde_json::json!({"kind":"test","n":1});
        let e1 = wrap(
            "a",
            "c1",
            "claimed",
            &payload,
            "GENESIS",
            "2026-10-08T19:00:00Z",
            &TEST_KEY,
        )
        .unwrap();
        let e2 = wrap(
            "a",
            "c2",
            "established",
            &payload,
            &e1.seal,
            "2026-10-08T19:00:01Z",
            &TEST_KEY,
        )
        .unwrap();
        let e3 = wrap(
            "a",
            "c3",
            "authorized",
            &payload,
            &e2.seal,
            "2026-10-08T19:00:02Z",
            &TEST_KEY,
        )
        .unwrap();
        verify_chain(&[e1, e2, e3], &TEST_KEY).unwrap();
    }

    #[test]
    fn chain_broken_prev_rejected() {
        let payload = serde_json::json!({"kind":"test","n":1});
        let e1 = wrap(
            "a",
            "c1",
            "claimed",
            &payload,
            "GENESIS",
            "2026-10-08T19:00:00Z",
            &TEST_KEY,
        )
        .unwrap();
        let mut e2 = wrap(
            "a",
            "c2",
            "established",
            &payload,
            &e1.seal,
            "2026-10-08T19:00:01Z",
            &TEST_KEY,
        )
        .unwrap();
        // Re-wrap e2 with a different prev_hash so the sig/seal are internally
        // consistent but the chain link is broken.
        e2 = wrap(
            "a",
            "c2",
            "established",
            &payload,
            "deadbeef",
            "2026-10-08T19:00:01Z",
            &TEST_KEY,
        )
        .unwrap();
        match verify_chain(&[e1, e2], &TEST_KEY) {
            Err(EnvelopeError::ChainBreak(1)) => {}
            other => panic!("expected ChainBreak(1), got {:?}", other),
        }
    }

    #[test]
    fn chain_not_genesis_rejected() {
        let payload = serde_json::json!({"kind":"test","n":1});
        let e1 = wrap(
            "a",
            "c1",
            "claimed",
            &payload,
            "x",
            "2026-10-08T19:00:00Z",
            &TEST_KEY,
        )
        .unwrap();
        match verify_chain(&[e1], &TEST_KEY) {
            Err(EnvelopeError::NotGenesis) => {}
            other => panic!("expected NotGenesis, got {:?}", other),
        }
    }

    #[test]
    fn bad_inputs_rejected() {
        let payload = serde_json::json!({"kind":"assertion"});
        match wrap(
            "a",
            "c",
            "bogus",
            &payload,
            "GENESIS",
            "2026-10-08T19:00:00Z",
            &TEST_KEY,
        ) {
            Err(EnvelopeError::BadStatus(_)) => {}
            other => panic!("expected BadStatus, got {:?}", other),
        }
        match wrap(
            "",
            "c",
            "claimed",
            &payload,
            "GENESIS",
            "2026-10-08T19:00:00Z",
            &TEST_KEY,
        ) {
            Err(EnvelopeError::EmptyActor) => {}
            other => panic!("expected EmptyActor, got {:?}", other),
        }
        match wrap(
            "a",
            "",
            "claimed",
            &payload,
            "GENESIS",
            "2026-10-08T19:00:00Z",
            &TEST_KEY,
        ) {
            Err(EnvelopeError::EmptyClaimId) => {}
            other => panic!("expected EmptyClaimId, got {:?}", other),
        }
        let arr = serde_json::json!([1, 2, 3]);
        match wrap(
            "a",
            "c",
            "claimed",
            &arr,
            "GENESIS",
            "2026-10-08T19:00:00Z",
            &TEST_KEY,
        ) {
            Err(EnvelopeError::NonObjectPayload) => {}
            other => panic!("expected NonObjectPayload, got {:?}", other),
        }
        let float_payload: serde_json::Value = serde_json::from_str("{\"x\":1.5}").unwrap();
        match wrap(
            "a",
            "c",
            "claimed",
            &float_payload,
            "GENESIS",
            "2026-10-08T19:00:00Z",
            &TEST_KEY,
        ) {
            Err(EnvelopeError::Canon(_)) => {}
            other => panic!("expected Canon, got {:?}", other),
        }
    }

    #[test]
    fn outbox_line_shape() {
        let line = outbox_line("id1", "2026-11-20T00:00:00Z", "factory.alert", 2, "x");
        assert!(line.starts_with("{\"id\":\"id1\",\"ts\":"));
        let v: serde_json::Value = serde_json::from_str(&line).unwrap();
        assert_eq!(v["id"], "id1");
        assert_eq!(v["ts"], "2026-11-20T00:00:00Z");
        assert_eq!(v["watch_id"], "factory-remediator");
        assert_eq!(v["kind"], "factory.alert");
        assert_eq!(v["exit"], 2);
        assert_eq!(v["output"], "x");
    }

    #[test]
    fn membrane_smoke() {
        let o = ReceiptSeal;
        assert_eq!(o.name(), "receipt-seal");
        assert!(matches!(o.layer(), Layer::Global));
        assert!(matches!(o.mutation_class(), MutationClass::ReadOnly));
        let ins = o.inputs();
        assert_eq!(ins.len(), 1);
        assert_eq!(ins[0].name, "Text");
        let outs = o.outputs();
        assert_eq!(outs.len(), 1);
        assert_eq!(outs[0].name, "ReceiptSeal");

        let key_hex = hex_encode(&TEST_KEY);
        let wrap_req = serde_json::json!({
            "op": "wrap",
            "actor": "luci",
            "claim_id": "c1",
            "status": "claimed",
            "payload": {"kind":"assertion"},
            "prev_hash": "GENESIS",
            "ts": "2026-10-08T19:00:00Z",
            "key_hex": key_hex,
        });
        let input = TypedValue::new(
            TypeRef::new(Layer::Global, "Text"),
            serde_json::json!(serde_json::to_string(&wrap_req).unwrap()),
        );
        let out = o.execute(&[input]).unwrap();
        assert_eq!(out.len(), 1);
        let data: ReceiptSealData = serde_json::from_value(out[0].data.clone()).unwrap();
        let env: Envelope = serde_json::from_str(&data.envelope_json).unwrap();
        assert_eq!(
            env.seal,
            "6c758ed9ce3cf66ab917e9efc860aae1f10b35e053e5281dd99f4f7073a778d0"
        );

        let verify_req = serde_json::json!({
            "op": "verify",
            "envelope": env,
            "key_hex": hex_encode(&TEST_KEY),
        });
        let input2 = TypedValue::new(
            TypeRef::new(Layer::Global, "Text"),
            serde_json::json!(serde_json::to_string(&verify_req).unwrap()),
        );
        let out2 = o.execute(&[input2]).unwrap();
        let data2: ReceiptSealData = serde_json::from_value(out2[0].data.clone()).unwrap();
        assert_eq!(data2.envelope_json, "{\"ok\":true}");
    }

    #[test]
    fn hex_decode_helper_works() {
        let b = hex_to_bytes("5a5a");
        assert_eq!(b, vec![0x5a, 0x5a]);
    }
}