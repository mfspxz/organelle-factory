//! Shared HTTP plumbing for factory LLM adapters.
//!
//! Rust port of `workers/adapters/_http.py` plus the credential-surrogate
//! half of the skill-creator `dynamic_credentials` helper
//! (`/opt/muse/skills/custom-connector-setup/bin/dynamic_credentials.py`).
//!
//! Credential handling is preserved EXACTLY: raw keys are never read,
//! printed, or persisted. Only `hsurr:*` surrogate values are attached,
//! and only to the provider's allowed host. The surrogate comes from
//! authd over its unix socket (`$JARVIS_AUTHD_SOCK` or
//! `/run/hatch/auth/authd.sock`); Sentinel/authd replace the surrogate
//! with the real credential on approved outbound requests.
//!
//! No surrogate or key material is ever logged. Error messages name the
//! credential and the host, never the value.

use serde_json::Value;
use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::time::Duration;
use ureq::Proxy;

/// Any provider-call failure: timeout, HTTP error, bad payload, auth.
/// Mirrors Python `AdapterError`; `RateLimited` is the same struct with
/// `kind == ErrorKind::RateLimited` so receipt messages can name the
/// Python exception type (`AdapterError` / `RateLimited`).
#[derive(Debug, Clone)]
pub struct AdapterError {
    pub kind: ErrorKind,
    pub message: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorKind {
    Adapter,
    RateLimited,
}

impl AdapterError {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            kind: ErrorKind::Adapter,
            message: message.into(),
        }
    }

    pub fn rate_limited(message: impl Into<String>) -> Self {
        Self {
            kind: ErrorKind::RateLimited,
            message: message.into(),
        }
    }

    /// The Python exception type name, for receipt messages
    /// (`generate failed: {Type}: {msg}`).
    pub fn py_type(&self) -> &'static str {
        match self.kind {
            ErrorKind::Adapter => "AdapterError",
            ErrorKind::RateLimited => "RateLimited",
        }
    }
}

impl std::fmt::Display for AdapterError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for AdapterError {}

/// Failure to load or apply a dynamic credential surrogate.
/// Mirrors `dynamic_credentials.DynamicCredentialError`.
#[derive(Debug, Clone)]
pub struct DynamicCredentialError(pub String);

impl std::fmt::Display for DynamicCredentialError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for DynamicCredentialError {}

const AUTHD_SOCKET_DEFAULT: &str = "/run/hatch/auth/authd.sock";
const SURROGATE_PATH: &str = "/v1/credentials/surrogate";

fn authd_socket_path() -> String {
    std::env::var("JARVIS_AUTHD_SOCK")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| AUTHD_SOCKET_DEFAULT.to_string())
}

fn dce<T>(msg: impl Into<String>) -> std::result::Result<T, DynamicCredentialError> {
    Err(DynamicCredentialError(msg.into()))
}

/// POST JSON to authd over its unix socket; return the response body text.
/// (Python: `_post_json_unix`.)
fn post_json_unix(
    socket_path: &str,
    path: &str,
    payload: &Value,
    timeout: Duration,
) -> std::result::Result<String, DynamicCredentialError> {
    let body = serde_json::to_string(payload)
        .map_err(|e| DynamicCredentialError(format!("cannot encode authd request: {e}")))?;
    let request = format!(
        "POST {path} HTTP/1.1\r\n\
         Host: authd.local\r\n\
         Content-Type: application/json\r\n\
         Content-Length: {}\r\n\
         Connection: close\r\n\
         \r\n",
        body.len()
    );
    let mut conn = UnixStream::connect(socket_path).map_err(|e| {
        DynamicCredentialError(format!("cannot connect to authd socket {socket_path}: {e}"))
    })?;
    conn.set_read_timeout(Some(timeout)).ok();
    conn.set_write_timeout(Some(timeout)).ok();
    conn.write_all(request.as_bytes()).map_err(|e| {
        DynamicCredentialError(format!("cannot write to authd socket: {e}"))
    })?;
    conn.write_all(body.as_bytes()).map_err(|e| {
        DynamicCredentialError(format!("cannot write to authd socket: {e}"))
    })?;
    let mut raw = Vec::new();
    conn.read_to_end(&mut raw).map_err(|e| {
        DynamicCredentialError(format!("cannot read from authd socket: {e}"))
    })?;
    let text = String::from_utf8_lossy(&raw).into_owned();
    let Some(sep) = text.find("\r\n\r\n") else {
        return dce("authd returned a malformed HTTP response");
    };
    let (headers, body) = text.split_at(sep);
    let body = &body[4..];
    let status_line = headers.lines().next().unwrap_or("");
    let parts: Vec<&str> = status_line.splitn(3, ' ').collect();
    if parts.len() < 2 || !parts[1].bytes().all(|b| b.is_ascii_digit()) {
        return dce(format!("authd returned malformed status: {status_line}"));
    }
    let status: u16 = parts[1].parse().unwrap_or(0);
    if status != 200 {
        return dce(format!(
            "authd {SURROGATE_PATH} returned HTTP {status}: {}",
            body.trim()
        ));
    }
    Ok(body.to_string())
}

/// How a surrogate value is attached to a request (authd `placement`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Placement {
    BearerHeader,
    CustomHeader(String),
    UrlPathSegment,
    QueryParam(String),
    /// Anything else, kept as raw JSON for the error message.
    Unsupported(Value),
}

/// One surrogated credential entry from authd.
#[derive(Debug, Clone)]
pub struct SurrogateEntry {
    pub surrogate: String,
    pub placement: Placement,
}

fn placement_from(value: &Value) -> Placement {
    match value {
        Value::String(s) if s == "bearer_header" => Placement::BearerHeader,
        Value::Object(map) => {
            if let Some(Value::String(h)) = map.get("custom_header") {
                return Placement::CustomHeader(h.clone());
            }
            if map.contains_key("url_path_segment") {
                return Placement::UrlPathSegment;
            }
            if let Some(Value::String(q)) = map.get("query_param") {
                return Placement::QueryParam(q.clone());
            }
            Placement::Unsupported(value.clone())
        }
        _ => Placement::Unsupported(value.clone()),
    }
}

/// Return one surrogated credential entry from authd.
/// (Python: `dynamic_credential_entry`.)
pub fn dynamic_credential_entry(
    credential_name: &str,
    entry_name: &str,
) -> std::result::Result<SurrogateEntry, DynamicCredentialError> {
    let text = post_json_unix(
        &authd_socket_path(),
        SURROGATE_PATH,
        &serde_json::json!({"name": credential_name}),
        Duration::from_secs(5),
    )?;
    let payload: Value = serde_json::from_str(&text)
        .map_err(|_| DynamicCredentialError("authd surrogate response was not JSON".into()))?;
    let empty = Vec::new();
    let entries = payload
        .get("credentials")
        .and_then(|c| c.as_array())
        .unwrap_or(&empty);
    for entry in entries {
        if entry.get("name").and_then(|n| n.as_str()) != Some(entry_name) {
            continue;
        }
        let surrogate = entry
            .get("surrogate")
            .and_then(|s| s.as_str())
            .unwrap_or("")
            .trim()
            .to_string();
        if !surrogate.starts_with("hsurr:") {
            return dce(format!(
                "authd returned a non-surrogate value for {credential_name}:{entry_name}"
            ));
        }
        let placement = entry
            .get("placement")
            .map(placement_from)
            .unwrap_or(Placement::Unsupported(Value::Null));
        return Ok(SurrogateEntry {
            surrogate,
            placement,
        });
    }
    dce(format!(
        "missing {entry_name} surrogate for credential {credential_name}"
    ))
}

/// Refuse an authenticated request to any host outside `allowed_hosts`.
/// (Python: `ensure_allowed_url`.)
pub fn ensure_allowed_url(
    url: &str,
    allowed_hosts: &[&str],
) -> std::result::Result<(), DynamicCredentialError> {
    let host = url::Url::parse(url)
        .ok()
        .and_then(|u| u.host_str().map(|h| h.to_lowercase()))
        .unwrap_or_default();
    let allowed: Vec<String> = allowed_hosts
        .iter()
        .map(|h| h.trim().to_lowercase())
        .filter(|h| !h.is_empty())
        .collect();
    if host.is_empty() || !allowed.iter().any(|a| a == &host) {
        let mut display = allowed.clone();
        display.sort();
        let display = if display.is_empty() {
            "<none>".to_string()
        } else {
            display.join(", ")
        };
        return dce(format!(
            "refusing authenticated request to {}; allowed hosts: {}",
            if host.is_empty() { "<missing host>" } else { &host },
            display
        ));
    }
    Ok(())
}

/// Resolve a surrogate into the HTTP headers that carry it.
/// (Python: `add_surrogate_to_request`, minus the urllib request object.)
/// Returns `(header_name, header_value)` pairs — values are surrogates,
/// never raw keys.
pub fn surrogate_headers(
    url: &str,
    credential_name: &str,
    entry_name: &str,
    allowed_hosts: &[&str],
) -> std::result::Result<Vec<(String, String)>, DynamicCredentialError> {
    ensure_allowed_url(url, allowed_hosts)?;
    let entry = dynamic_credential_entry(credential_name, entry_name)?;
    match entry.placement {
        Placement::BearerHeader => Ok(vec![(
            "Authorization".to_string(),
            format!("Bearer {}", entry.surrogate),
        )]),
        Placement::CustomHeader(name) => Ok(vec![(name, entry.surrogate)]),
        Placement::UrlPathSegment => dce(
            "url_path_segment credentials must be applied before Request creation",
        ),
        Placement::QueryParam(_) => dce(
            "query_param credentials must be applied to the URL before Request \
             creation; use url_with_surrogate_query_param(...)",
        ),
        Placement::Unsupported(value) => dce(format!(
            "unsupported credential placement: {}",
            serde_json::to_string(&value).unwrap_or_else(|_| "?".to_string())
        )),
    }
}

/// Build a ureq agent with a global timeout and the environment proxy
/// (Python urllib honors `HTTP(S)_PROXY` by default; ureq needs it
/// explicitly via `Proxy::try_from_env`).
///
/// TLS roots come from the PLATFORM verifier, not WebPKI: the sandbox
/// egress proxy MITMs TLS with a local CA installed in the system bundle
/// (`SSL_CERT_FILE=/run/hatch/egress-tls/ca-bundle.pem`). WebPKI roots
/// alone reject it (`UnknownIssuer`); the platform verifier reads the
/// system store, exactly like Python's urllib/OpenSSL. Verification stays
/// fully enabled — this is not a bypass.
fn agent_for(timeout_secs: u64) -> ureq::Agent {
    let tls = ureq::tls::TlsConfig::builder()
        .root_certs(ureq::tls::RootCerts::PlatformVerifier)
        .build();
    let config = ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(timeout_secs.max(1))))
        .http_status_as_error(false)
        .proxy(Proxy::try_from_env())
        .tls_config(tls)
        .build();
    ureq::Agent::new_with_config(config)
}

/// POST an OpenAI-compatible `/chat/completions` request with a hard timeout.
///
/// Raises `AdapterError` on timeout, HTTP failure, credential problems, or
/// non-JSON responses. Never hangs past `timeout_secs`.
/// (Python: `post_chat_completions`.)
pub fn post_chat_completions(
    url: &str,
    credential: &str,
    allowed_host: &str,
    payload: &Value,
    timeout_secs: u64,
) -> std::result::Result<Value, AdapterError> {
    let headers = surrogate_headers(url, credential, "access_token", &[allowed_host])
        .map_err(|e| AdapterError::new(format!("credential attach failed for {credential}: {e}")))?;
    post_json_with_headers(url, &headers, payload, timeout_secs)
}

/// What can go wrong in a raw POST, before provider-specific text is
/// applied. `post_chat_completions` and the gemini local-key path map
/// these differently (the Python has two different except blocks).
#[derive(Debug)]
pub enum PostError {
    Timeout,
    HttpStatus { code: u16, body: String },
    Transport(ureq::Error),
    BadJson,
}

/// Raw POST: headers + compact JSON body, global timeout, env proxy.
/// Returns the parsed JSON on 2xx, else a [`PostError`].
pub fn post_json_inner(
    url: &str,
    headers: &[(String, String)],
    payload: &Value,
    timeout_secs: u64,
) -> std::result::Result<Value, PostError> {
    let agent = agent_for(timeout_secs);
    // Compact JSON body (Python: json.dumps — same content, its default
    // separators add spaces; providers parse JSON, not bytes).
    let body_bytes = match serde_json::to_string(payload) {
        Ok(b) => b,
        Err(e) => {
            return Err(PostError::Transport(ureq::Error::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("cannot encode request payload: {e}"),
            ))))
        }
    };
    let mut req = agent.post(url).header("Content-Type", "application/json");
    for (name, value) in headers {
        req = req.header(name.as_str(), value.as_str());
    }
    let resp = match req.send(body_bytes.as_bytes()) {
        Ok(r) => r,
        Err(ureq::Error::Timeout(_)) => return Err(PostError::Timeout),
        Err(e) => return Err(PostError::Transport(e)),
    };
    let status = resp.status();
    let mut body = resp.into_body();
    if status.is_success() {
        match body.read_json::<Value>() {
            Ok(v) => Ok(v),
            Err(_) => Err(PostError::BadJson),
        }
    } else {
        let text = body.read_to_string().unwrap_or_default();
        Err(PostError::HttpStatus {
            code: status.as_u16(),
            body: text.chars().take(500).collect(),
        })
    }
}

/// Map a [`PostError`] onto the Python `post_chat_completions` text.
pub fn map_post_error(e: PostError, url: &str, timeout_secs: u64) -> AdapterError {
    match e {
        PostError::Timeout => AdapterError::new(format!(
            "request timed out after {timeout_secs}s: {url}"
        )),
        PostError::HttpStatus { code, body } => {
            AdapterError::new(format!("HTTP {code} from {url}: {body}"))
        }
        PostError::Transport(ureq::Error::Io(inner)) => {
            AdapterError::new(format!("connection failed for {url}: {inner}"))
        }
        PostError::Transport(ureq::Error::HostNotFound) => {
            AdapterError::new(format!("connection failed for {url}: host not found"))
        }
        PostError::Transport(other) => {
            AdapterError::new(format!("connection failed for {url}: {other}"))
        }
        PostError::BadJson => AdapterError::new(format!(
            "bad response payload from {url}: provider response was not valid JSON"
        )),
    }
}

/// Map a [`PostError`] onto the gemini local-key path's generic handler
/// text: `router call failed: {PythonType}: {msg[:300]}`.
/// (Python gemini `_post_with_local_key` catches everything except timeout
/// and formats it this way.)
pub fn map_router_error(e: PostError, url: &str, timeout_secs: u64) -> AdapterError {
    match e {
        PostError::Timeout => AdapterError::new(format!(
            "request timed out after {timeout_secs}s: {url}"
        )),
        PostError::HttpStatus { code, .. } => {
            let reason = ureq::http::StatusCode::from_u16(code)
                .ok()
                .and_then(|s| s.canonical_reason())
                .unwrap_or("");
            AdapterError::new(format!(
                "router call failed: HTTPError: HTTP Error {code}: {reason}"
            ))
        }
        PostError::Transport(ureq::Error::Io(inner)) => AdapterError::new(format!(
            "router call failed: URLError: {}",
            truncate_chars(&inner.to_string(), 300)
        )),
        PostError::Transport(ureq::Error::HostNotFound) => AdapterError::new(
            "router call failed: URLError: host not found".to_string(),
        ),
        PostError::Transport(other) => AdapterError::new(format!(
            "router call failed: Error: {}",
            truncate_chars(&other.to_string(), 300)
        )),
        PostError::BadJson => AdapterError::new(
            "router call failed: DynamicCredentialError: \
             provider response was not valid JSON",
        ),
    }
}

/// POST JSON with explicit headers (surrogate headers, or a local bearer
/// key for the gemini/router path). Error text matches the Python's
/// `post_chat_completions` (HTTP status + body, timeout, connection).
pub fn post_json_with_headers(
    url: &str,
    headers: &[(String, String)],
    payload: &Value,
    timeout_secs: u64,
) -> std::result::Result<Value, AdapterError> {
    post_json_inner(url, headers, payload, timeout_secs)
        .map_err(|e| map_post_error(e, url, timeout_secs))
}

pub fn truncate_chars(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}

/// Pull the assistant's text out of a `/chat/completions` response.
///
/// If the model leaked chain-of-thought into `reasoning_content` while
/// leaving `content` empty, that is treated as a failure (documented
/// DeepSeek behavior) rather than silently returned as code.
/// (Python: `extract_content`.)
pub fn extract_content(response: &Value) -> std::result::Result<String, AdapterError> {
    let choices = response
        .get("choices")
        .and_then(|c| c.as_array())
        .cloned()
        .unwrap_or_default();
    if choices.is_empty() {
        return Err(AdapterError::new("response contained no choices"));
    }
    let message = choices[0]
        .get("message")
        .cloned()
        .unwrap_or(Value::Null);
    if let Some(content) = message.get("content").and_then(|c| c.as_str()) {
        if !content.trim().is_empty() {
            return Ok(content.to_string());
        }
    }
    if let Some(rc) = message.get("reasoning_content") {
        if py_truthy(rc) {
            return Err(AdapterError::new(
                "provider returned reasoning_content with empty content \
                 (chain-of-thought leak); refusing to use as generated code",
            ));
        }
    }
    Err(AdapterError::new("response contained no usable content"))
}

/// Python truthiness for a JSON value.
fn py_truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().map(|f| f != 0.0).unwrap_or(false),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}
