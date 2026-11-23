//! Allowlisted executor: the ONLY unit permitted to call `std::process`.
//!
//! Every spawn runs in its own process group (`process_group(0)`) with a hard
//! timeout; `ExecResult.pgid` carries the child's process-group id so the
//! lane-written CLI (which links libc) can `kill(-pgid)` the whole group on
//! timeout — the direct-child-only kill repeats the estate's diagnosed
//! load-81 failure (WO-CR-01); the no-libc constraint binds the factory units,
//! not the CLI. Detached scheduler relaunch (WO-CR-03) is a separate spawn
//! path: `launch_detached` spawns in its own process group with stdio to a log
//! file and returns immediately with the pid — it NEVER waits.

use std::fs::OpenOptions;
use std::io::Read;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use organelle_core::{Layer, MutationClass, Organelle, OrganelleError, TypeRef, TypedValue};
use serde::{Deserialize, Serialize};

const TAIL_LINES: usize = 40;
const POLL_MS: u64 = 100;
const DRAIN_GRACE_MS: u64 = 500;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExecResult {
    pub command: String,
    pub exit_code: i64,
    pub timed_out: bool,
    pub stdout_tail: Vec<String>,
    pub stderr_tail: Vec<String>,
    #[serde(default)]
    pub pgid: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LaunchSpec {
    pub binary: String,
    pub work_order: String,
    pub parallel: i64,
    pub input_hash: String,
    pub timeout_secs: i64,
    pub workdir: String,
    pub providers: String,
    pub nvidia_model: String,
    pub nvidia_fast_model: String,
    pub nvidia_medium_model: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DetachedLaunch {
    pub pid: i64,
    pub log_path: String,
}

#[derive(Debug, thiserror::Error)]
pub enum ExecutorError {
    #[error("refused: {0}")]
    Refused(String),
    #[error("spawn failed: {0}")]
    Spawn(String),
    #[error("io error: {0}")]
    Io(String),
    #[error("timeout after {0}s: {1}")]
    Timeout(i64, String),
}

pub fn launch_argv(spec: &LaunchSpec) -> Vec<String> {
    vec![
        spec.binary.clone(),
        "--work-order".to_string(),
        spec.work_order.clone(),
        "--parallel".to_string(),
        spec.parallel.to_string(),
        "--input-hash".to_string(),
        spec.input_hash.clone(),
        "--timeout".to_string(),
        spec.timeout_secs.to_string(),
        "--workdir".to_string(),
        spec.workdir.clone(),
    ]
}

pub fn launch_env(spec: &LaunchSpec, cargo_bin: &str, base_path: &str) -> Vec<(String, String)> {
    vec![
        ("FACTORY_PROVIDERS".to_string(), spec.providers.clone()),
        ("FACTORY_NVIDIA_MODEL".to_string(), spec.nvidia_model.clone()),
        (
            "FACTORY_NVIDIA_FAST_MODEL".to_string(),
            spec.nvidia_fast_model.clone(),
        ),
        (
            "FACTORY_NVIDIA_MEDIUM_MODEL".to_string(),
            spec.nvidia_medium_model.clone(),
        ),
        ("PATH".to_string(), format!("{}:{}", cargo_bin, base_path)),
    ]
}

pub fn verifier_argv(
    verifier_binary: &str,
    wave_dir: &str,
    receipt: &str,
    repo: &str,
    worker_id: &str,
    timeout_secs: i64,
) -> Vec<String> {
    vec![
        verifier_binary.to_string(),
        "--wave-dir".to_string(),
        wave_dir.to_string(),
        "--receipt".to_string(),
        receipt.to_string(),
        "--repo".to_string(),
        repo.to_string(),
        "--worker-id".to_string(),
        worker_id.to_string(),
        "--timeout".to_string(),
        timeout_secs.to_string(),
    ]
}

fn tail_lines(bytes: &[u8]) -> Vec<String> {
    let text = String::from_utf8_lossy(bytes);
    let mut lines: Vec<String> = text.split('\n').map(|s| s.to_string()).collect();
    // Drop a trailing empty element produced by a final newline.
    if let Some(last) = lines.last() {
        if last.is_empty() {
            lines.pop();
        }
    }
    if lines.len() > TAIL_LINES {
        let start = lines.len() - TAIL_LINES;
        lines.split_off(start)
    } else {
        lines
    }
}

fn drain_pipe<R: Read + Send + 'static>(mut pipe: R) -> mpsc::Receiver<Vec<u8>> {
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = pipe.read_to_end(&mut buf);
        let _ = tx.send(buf);
    });
    rx
}

fn collect_drain(rx: mpsc::Receiver<Vec<u8>>) -> Vec<u8> {
    match rx.recv_timeout(Duration::from_millis(DRAIN_GRACE_MS)) {
        Ok(buf) => buf,
        Err(_) => Vec::new(),
    }
}

pub fn run_timeout(
    argv: &[String],
    cwd: &str,
    timeout_secs: i64,
    env: &[(String, String)],
) -> Result<ExecResult, ExecutorError> {
    if argv.is_empty() {
        return Err(ExecutorError::Refused("empty command".to_string()));
    }
    let command_str = argv.join(" ");

    let mut cmd = Command::new(&argv[0]);
    cmd.args(&argv[1..])
        .current_dir(cwd)
        .envs(env.iter().cloned())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    cmd.process_group(0);

    let mut child: Child = cmd
        .spawn()
        .map_err(|e| ExecutorError::Spawn(format!("{}", e)))?;

    let pgid = child.id() as i64;

    let stdout_rx = child.stdout.take().map(drain_pipe);
    let stderr_rx = child.stderr.take().map(drain_pipe);

    let deadline = Instant::now() + Duration::from_secs(timeout_secs.max(1) as u64);
    let mut timed_out = false;
    let mut status_code: i64 = -1;

    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                status_code = status.code().map(|c| c as i64).unwrap_or(-1);
                break;
            }
            Ok(None) => {
                if Instant::now() >= deadline {
                    timed_out = true;
                    let _ = child.kill();
                    let _ = child.wait();
                    status_code = -1;
                    break;
                }
                thread::sleep(Duration::from_millis(POLL_MS));
            }
            Err(e) => {
                return Err(ExecutorError::Io(format!("{}", e)));
            }
        }
    }

    let stdout_bytes = stdout_rx.map(collect_drain).unwrap_or_default();
    let stderr_bytes = stderr_rx.map(collect_drain).unwrap_or_default();

    Ok(ExecResult {
        command: command_str,
        exit_code: status_code,
        timed_out,
        stdout_tail: tail_lines(&stdout_bytes),
        stderr_tail: tail_lines(&stderr_bytes),
        pgid,
    })
}

pub fn launch_detached(
    argv: &[String],
    cwd: &str,
    log_path: &str,
    env: &[(String, String)],
) -> Result<DetachedLaunch, ExecutorError> {
    if argv.is_empty() {
        return Err(ExecutorError::Refused("empty command".to_string()));
    }
    let file_name = Path::new(&argv[0])
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("");
    if file_name != "organelle-factory" {
        return Err(ExecutorError::Refused(
            "detached launch is scheduler-only".to_string(),
        ));
    }

    let log_file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(log_path)
        .map_err(|_| ExecutorError::Spawn(format!("cannot open log file: {}", log_path)))?;
    let log_clone = log_file
        .try_clone()
        .map_err(|e| ExecutorError::Spawn(format!("{}", e)))?;

    let mut cmd = Command::new(&argv[0]);
    cmd.args(&argv[1..])
        .current_dir(cwd)
        .envs(env.iter().cloned())
        .stdin(Stdio::null())
        .stdout(Stdio::from(log_file))
        .stderr(Stdio::from(log_clone));
    cmd.process_group(0);

    let child = cmd
        .spawn()
        .map_err(|e| ExecutorError::Spawn(format!("{}", e)))?;

    Ok(DetachedLaunch {
        pid: child.id() as i64,
        log_path: log_path.to_string(),
    })
}

fn canonicalize_or_refuse(p: &str) -> Result<PathBuf, ExecutorError> {
    std::fs::canonicalize(p).map_err(|_| ExecutorError::Refused(format!("cannot resolve: {}", p)))
}

fn is_under(child: &Path, parent: &Path) -> bool {
    child.starts_with(parent) && child != parent
}

pub fn check_free_path(
    path: &str,
    factory_root: &str,
    live_target_dirs: &[String],
) -> Result<(), ExecutorError> {
    let root = canonicalize_or_refuse(factory_root)?;
    let target = canonicalize_or_refuse(path)?;

    let shared_target = root.join("shared-target");
    let jobs_dir = root.join("jobs");

    // (d) bare roots are never freed.
    if target == shared_target || target == jobs_dir || target == root {
        return Err(ExecutorError::Refused(
            "refusing to free a root dir".to_string(),
        ));
    }

    // (b) allowlist: under shared-target/ OR under jobs/<job>/assembly/target/.
    let mut allowed = is_under(&target, &shared_target);
    if !allowed {
        if let Ok(rel) = target.strip_prefix(&jobs_dir) {
            let comps: Vec<_> = rel.components().collect();
            // jobs/<job>/assembly/target[/...] => at least 3
            // components (D-2: the candidate itself is exactly 3;
            // the old >=4 refused it always). Deeper paths under
            // target/ stay allowed; jobs/<job>/assembly (2 comps)
            // stays refused.
            if comps.len() >= 3 {
                let c1 = comps[1].as_os_str();
                let c2 = comps[2].as_os_str();
                if c1 == "assembly" && c2 == "target" {
                    allowed = true;
                }
            }
        }
    }
    if !allowed {
        return Err(ExecutorError::Refused(
            "free path outside allowlist".to_string(),
        ));
    }

    // (c) not equal to / under any live target dir.
    for live in live_target_dirs {
        if let Ok(live_canon) = std::fs::canonicalize(live) {
            if target == live_canon || target.starts_with(&live_canon) {
                return Err(ExecutorError::Refused("target dir is live".to_string()));
            }
        }
    }

    Ok(())
}

pub fn check_command_allowed(argv: &[String]) -> Result<(), ExecutorError> {
    if argv.is_empty() {
        return Err(ExecutorError::Refused(
            "command not in executor allowlist".to_string(),
        ));
    }
    let file_name = Path::new(&argv[0])
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("");
    // NOTE: the ledger.py restriction on python3, the rev-parse HEAD restriction
    // on git, and the free-path approval for rm are the CALLER's job; this
    // function checks argv[0] only. The allowlist is a SAFETY NET, not the
    // authorization: the planner decides WHAT runs.
    match file_name {
        "organelle-factory" | "adv-verifier" | "cargo" | "python3" | "git" | "rm" => Ok(()),
        _ => Err(ExecutorError::Refused(
            "command not in executor allowlist".to_string(),
        )),
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Executor;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExecutorData {
    pub json: String,
}

fn parse_env(v: &serde_json::Value) -> Result<Vec<(String, String)>, OrganelleError> {
    let arr = v
        .as_array()
        .ok_or_else(|| OrganelleError::ExecutionFailed("env must be array".into()))?;
    let mut out = Vec::with_capacity(arr.len());
    for pair in arr {
        let p = pair
            .as_array()
            .ok_or_else(|| OrganelleError::ExecutionFailed("env entry must be array".into()))?;
        if p.len() != 2 {
            return Err(OrganelleError::ExecutionFailed(
                "env entry must have 2 elements".into(),
            ));
        }
        let k = p[0]
            .as_str()
            .ok_or_else(|| OrganelleError::ExecutionFailed("env key must be string".into()))?;
        let val = p[1]
            .as_str()
            .ok_or_else(|| OrganelleError::ExecutionFailed("env value must be string".into()))?;
        out.push((k.to_string(), val.to_string()));
    }
    Ok(out)
}

fn parse_argv(v: &serde_json::Value) -> Result<Vec<String>, OrganelleError> {
    let arr = v
        .as_array()
        .ok_or_else(|| OrganelleError::ExecutionFailed("argv must be array".into()))?;
    let mut out = Vec::with_capacity(arr.len());
    for item in arr {
        let s = item
            .as_str()
            .ok_or_else(|| OrganelleError::ExecutionFailed("argv element must be string".into()))?;
        out.push(s.to_string());
    }
    Ok(out)
}

fn err_to_organelle(e: ExecutorError) -> OrganelleError {
    OrganelleError::ExecutionFailed(format!("{}", e))
}

impl Organelle for Executor {
    fn name(&self) -> &str {
        "executor"
    }
    fn layer(&self) -> Layer {
        Layer::Global
    }
    fn mutation_class(&self) -> MutationClass {
        MutationClass::ExternalEffect
    }
    fn inputs(&self) -> Vec<TypeRef> {
        vec![TypeRef::new(Layer::Global, "Text")]
    }
    fn outputs(&self) -> Vec<TypeRef> {
        vec![TypeRef::new(Layer::Global, "Executor")]
    }
    fn execute(&self, inputs: &[TypedValue]) -> Result<Vec<TypedValue>, OrganelleError> {
        let raw = inputs
            .first()
            .and_then(|v| v.data.as_str())
            .ok_or_else(|| OrganelleError::ExecutionFailed("expected string".into()))?;
        let req: serde_json::Value = serde_json::from_str(raw)
            .map_err(|e| OrganelleError::ExecutionFailed(format!("bad json: {}", e)))?;
        let op = req
            .get("op")
            .and_then(|v| v.as_str())
            .ok_or_else(|| OrganelleError::ExecutionFailed("missing op".into()))?;

        let json_out: serde_json::Value = match op {
            "launch_argv" => {
                let spec_val = req
                    .get("spec")
                    .ok_or_else(|| OrganelleError::ExecutionFailed("missing spec".into()))?;
                let spec: LaunchSpec = serde_json::from_value(spec_val.clone())
                    .map_err(|e| OrganelleError::ExecutionFailed(format!("bad spec: {}", e)))?;
                serde_json::to_value(launch_argv(&spec))
                    .map_err(|e| OrganelleError::ExecutionFailed(format!("{}", e)))?
            }
            "verifier_argv" => {
                let get_str = |k: &str| -> Result<String, OrganelleError> {
                    req.get(k)
                        .and_then(|v| v.as_str())
                        .map(|s| s.to_string())
                        .ok_or_else(|| {
                            OrganelleError::ExecutionFailed(format!("missing {}", k))
                        })
                };
                let vb = get_str("verifier_binary")?;
                let wd = get_str("wave_dir")?;
                let rc = get_str("receipt")?;
                let rp = get_str("repo")?;
                let wi = get_str("worker_id")?;
                let ts = req
                    .get("timeout_secs")
                    .and_then(|v| v.as_i64())
                    .ok_or_else(|| {
                        OrganelleError::ExecutionFailed("missing timeout_secs".into())
                    })?;
                serde_json::to_value(verifier_argv(&vb, &wd, &rc, &rp, &wi, ts))
                    .map_err(|e| OrganelleError::ExecutionFailed(format!("{}", e)))?
            }
            "run" => {
                let argv = parse_argv(
                    req.get("argv")
                        .ok_or_else(|| OrganelleError::ExecutionFailed("missing argv".into()))?,
                )?;
                let cwd = req
                    .get("cwd")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| OrganelleError::ExecutionFailed("missing cwd".into()))?;
                let ts = req
                    .get("timeout_secs")
                    .and_then(|v| v.as_i64())
                    .ok_or_else(|| {
                        OrganelleError::ExecutionFailed("missing timeout_secs".into())
                    })?;
                let env = parse_env(
                    req.get("env")
                        .ok_or_else(|| OrganelleError::ExecutionFailed("missing env".into()))?,
                )?;
                let res = run_timeout(&argv, cwd, ts, &env).map_err(err_to_organelle)?;
                serde_json::to_value(res)
                    .map_err(|e| OrganelleError::ExecutionFailed(format!("{}", e)))?
            }
            "launch_detached" => {
                let argv = parse_argv(
                    req.get("argv")
                        .ok_or_else(|| OrganelleError::ExecutionFailed("missing argv".into()))?,
                )?;
                let cwd = req
                    .get("cwd")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| OrganelleError::ExecutionFailed("missing cwd".into()))?;
                let log_path = req
                    .get("log_path")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| OrganelleError::ExecutionFailed("missing log_path".into()))?;
                let env = parse_env(
                    req.get("env")
                        .ok_or_else(|| OrganelleError::ExecutionFailed("missing env".into()))?,
                )?;
                let res = launch_detached(&argv, cwd, log_path, &env).map_err(err_to_organelle)?;
                serde_json::to_value(res)
                    .map_err(|e| OrganelleError::ExecutionFailed(format!("{}", e)))?
            }
            "check_free" => {
                let path = req
                    .get("path")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| OrganelleError::ExecutionFailed("missing path".into()))?;
                let root = req
                    .get("factory_root")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| {
                        OrganelleError::ExecutionFailed("missing factory_root".into())
                    })?;
                let live_val = req.get("live_target_dirs").ok_or_else(|| {
                    OrganelleError::ExecutionFailed("missing live_target_dirs".into())
                })?;
                let live_arr = live_val.as_array().ok_or_else(|| {
                    OrganelleError::ExecutionFailed("live_target_dirs must be array".into())
                })?;
                let mut live = Vec::with_capacity(live_arr.len());
                for item in live_arr {
                    let s = item.as_str().ok_or_else(|| {
                        OrganelleError::ExecutionFailed(
                            "live_target_dirs element must be string".into(),
                        )
                    })?;
                    live.push(s.to_string());
                }
                check_free_path(path, root, &live).map_err(err_to_organelle)?;
                serde_json::json!({"ok": true})
            }
            "check_command" => {
                let argv = parse_argv(
                    req.get("argv")
                        .ok_or_else(|| OrganelleError::ExecutionFailed("missing argv".into()))?,
                )?;
                check_command_allowed(&argv).map_err(err_to_organelle)?;
                serde_json::json!({"ok": true})
            }
            other => {
                return Err(OrganelleError::ExecutionFailed(format!(
                    "unknown op: {}",
                    other
                )));
            }
        };

        let data = ExecutorData {
            json: serde_json::to_string(&json_out)
                .map_err(|e| OrganelleError::ExecutionFailed(format!("{}", e)))?,
        };
        let out_val = serde_json::to_value(&data)
            .map_err(|e| OrganelleError::ExecutionFailed(format!("{}", e)))?;
        Ok(vec![TypedValue::new(
            TypeRef::new(Layer::Global, "Executor"),
            out_val,
        )])
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn scratch_dir(test_name: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let pid = std::process::id();
        let dir = std::env::temp_dir().join(format!(
            "executor-test-{}-{}-{}",
            test_name, pid, nanos
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write_stub(dir: &Path, name: &str, body: &str) -> PathBuf {
        let p = dir.join(name);
        std::fs::write(&p, body).unwrap();
        let mut perms = std::fs::metadata(&p).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&p, perms).unwrap();
        p
    }

    fn cleanup(dir: &Path) {
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn launch_argv_shape_exact() {
        let spec = LaunchSpec {
            binary: "/x/organelle-factory".to_string(),
            work_order: "/x/wo.txt".to_string(),
            parallel: 6,
            input_hash: "ab12".to_string(),
            timeout_secs: 1200,
            workdir: "/x/jobs/j1".to_string(),
            providers: "p".to_string(),
            nvidia_model: "m".to_string(),
            nvidia_fast_model: "f".to_string(),
            nvidia_medium_model: "mm".to_string(),
        };
        let argv = launch_argv(&spec);
        assert_eq!(
            argv,
            vec![
                "/x/organelle-factory",
                "--work-order",
                "/x/wo.txt",
                "--parallel",
                "6",
                "--input-hash",
                "ab12",
                "--timeout",
                "1200",
                "--workdir",
                "/x/jobs/j1",
            ]
        );
    }

    #[test]
    fn launch_env_shape() {
        let spec = LaunchSpec {
            binary: "b".to_string(),
            work_order: "w".to_string(),
            parallel: 1,
            input_hash: "h".to_string(),
            timeout_secs: 1,
            workdir: "d".to_string(),
            providers: "prov".to_string(),
            nvidia_model: "nm".to_string(),
            nvidia_fast_model: "nf".to_string(),
            nvidia_medium_model: "nmm".to_string(),
        };
        let env = launch_env(&spec, "/cargo/bin", "/base/path");
        let map: std::collections::HashMap<_, _> = env.into_iter().collect();
        assert_eq!(map.get("FACTORY_PROVIDERS").unwrap(), "prov");
        assert_eq!(map.get("FACTORY_NVIDIA_MODEL").unwrap(), "nm");
        assert_eq!(map.get("FACTORY_NVIDIA_FAST_MODEL").unwrap(), "nf");
        assert_eq!(map.get("FACTORY_NVIDIA_MEDIUM_MODEL").unwrap(), "nmm");
        assert!(map.get("PATH").unwrap().starts_with("/cargo/bin:"));
    }

    #[test]
    fn verifier_argv_shape_exact() {
        let argv = verifier_argv(
            "/x/adv-verifier",
            "/x/jobs/j1",
            "/x/r.json",
            "/x/factory",
            "j1-u2",
            120,
        );
        assert_eq!(
            argv,
            vec![
                "/x/adv-verifier",
                "--wave-dir",
                "/x/jobs/j1",
                "--receipt",
                "/x/r.json",
                "--repo",
                "/x/factory",
                "--worker-id",
                "j1-u2",
                "--timeout",
                "120",
            ]
        );
    }

    #[test]
    fn run_echo_succeeds() {
        let dir = scratch_dir("run_echo_succeeds");
        let stub = write_stub(&dir, "echo.sh", "#!/bin/sh\necho hello\n");
        let argv = vec![stub.to_string_lossy().to_string()];
        let res = run_timeout(&argv, dir.to_str().unwrap(), 5, &[]).unwrap();
        assert_eq!(res.exit_code, 0);
        assert!(!res.timed_out);
        assert_eq!(res.stdout_tail, vec!["hello".to_string()]);
        cleanup(&dir);
    }

    #[test]
    fn run_timeout_kills() {
        let dir = scratch_dir("run_timeout_kills");
        let stub = write_stub(&dir, "sleep.sh", "#!/bin/sh\nsleep 30\n");
        let argv = vec![stub.to_string_lossy().to_string()];
        let start = Instant::now();
        let res = run_timeout(&argv, dir.to_str().unwrap(), 1, &[]).unwrap();
        let elapsed = start.elapsed();
        assert!(res.timed_out);
        assert_eq!(res.exit_code, -1);
        assert!(elapsed < Duration::from_secs(10));
        cleanup(&dir);
    }

    #[test]
    fn run_nonexistent_binary_errors() {
        let argv = vec!["/nonexistent/binary-xyz".to_string()];
        let res = run_timeout(&argv, "/tmp", 1, &[]);
        match res {
            Err(ExecutorError::Spawn(_)) => {}
            other => panic!("expected Spawn error, got {:?}", other),
        }
    }

    #[test]
    fn check_free_allows_incremental() {
        let dir = scratch_dir("check_free_allows_incremental");
        let inc = dir.join("shared-target/j1/debug/incremental");
        std::fs::create_dir_all(&inc).unwrap();
        let res = check_free_path(
            inc.to_str().unwrap(),
            dir.to_str().unwrap(),
            &[],
        );
        assert!(res.is_ok(), "expected Ok, got {:?}", res);
        cleanup(&dir);
    }

    #[test]
    fn check_free_allows_assembly_target() {
        // D-2: jobs/<job>/assembly/target is exactly 3 components
        // under jobs/ — allowed with an empty live list AND with
        // the job's shared-target dir live (the assembly path is
        // not under shared-target); jobs/<job>/assembly alone (2
        // comps) stays refused.
        let dir = scratch_dir("check_free_allows_assembly_target");
        let target = dir.join("jobs/j1/assembly/target");
        std::fs::create_dir_all(&target).unwrap();
        let res = check_free_path(target.to_str().unwrap(), dir.to_str().unwrap(), &[]);
        assert!(res.is_ok(), "expected Ok, got {:?}", res);
        let live = vec![dir
            .join("shared-target/j1")
            .to_string_lossy()
            .to_string()];
        std::fs::create_dir_all(&live[0]).unwrap();
        let res2 = check_free_path(target.to_str().unwrap(), dir.to_str().unwrap(), &live);
        assert!(res2.is_ok(), "expected Ok with live shared-target, got {:?}", res2);
        let assembly = dir.join("jobs/j1/assembly");
        let res3 = check_free_path(assembly.to_str().unwrap(), dir.to_str().unwrap(), &[]);
        match res3 {
            Err(ExecutorError::Refused(_)) => {}
            other => panic!("expected Refused for assembly alone, got {:?}", other),
        }
        cleanup(&dir);
    }

    #[test]
    fn check_free_refuses_live() {
        let dir = scratch_dir("check_free_refuses_live");
        let inc = dir.join("shared-target/j1/debug/incremental");
        std::fs::create_dir_all(&inc).unwrap();
        let live = vec![inc.to_string_lossy().to_string()];
        let res = check_free_path(inc.to_str().unwrap(), dir.to_str().unwrap(), &live);
        match res {
            Err(ExecutorError::Refused(_)) => {}
            other => panic!("expected Refused, got {:?}", other),
        }
        cleanup(&dir);
    }

    #[test]
    fn check_free_refuses_outside() {
        let dir = scratch_dir("check_free_refuses_outside");
        let res = check_free_path("/etc/passwd", dir.to_str().unwrap(), &[]);
        match res {
            Err(ExecutorError::Refused(_)) => {}
            other => panic!("expected Refused for /etc/passwd, got {:?}", other),
        }
        let state = dir.join("jobs/j1/state.json");
        std::fs::create_dir_all(state.parent().unwrap()).unwrap();
        std::fs::write(&state, "{}").unwrap();
        let res2 = check_free_path(state.to_str().unwrap(), dir.to_str().unwrap(), &[]);
        match res2 {
            Err(ExecutorError::Refused(_)) => {}
            other => panic!("expected Refused for state.json, got {:?}", other),
        }
        cleanup(&dir);
    }

    #[test]
    fn check_free_refuses_root() {
        let dir = scratch_dir("check_free_refuses_root");
        let shared = dir.join("shared-target");
        std::fs::create_dir_all(&shared).unwrap();
        let res = check_free_path(shared.to_str().unwrap(), dir.to_str().unwrap(), &[]);
        match res {
            Err(ExecutorError::Refused(_)) => {}
            other => panic!("expected Refused for root, got {:?}", other),
        }
        cleanup(&dir);
    }

    #[test]
    fn check_command_allowlist() {
        assert!(check_command_allowed(&["organelle-factory".to_string()]).is_ok());
        assert!(check_command_allowed(&["adv-verifier".to_string()]).is_ok());
        assert!(check_command_allowed(&["cargo".to_string(), "test".to_string()]).is_ok());
        assert!(check_command_allowed(&["python3".to_string()]).is_ok());
        assert!(check_command_allowed(&["git".to_string()]).is_ok());
        assert!(check_command_allowed(&["rm".to_string()]).is_ok());
        assert!(check_command_allowed(&["curl".to_string(), "x".to_string()]).is_err());
        assert!(check_command_allowed(&[
            "bash".to_string(),
            "-c".to_string(),
            "rm -rf /".to_string()
        ])
        .is_err());
        assert!(check_command_allowed(&[]).is_err());
    }

    #[test]
    fn exec_result_carries_pgid() {
        let dir = scratch_dir("exec_result_carries_pgid");
        let stub = write_stub(&dir, "echo.sh", "#!/bin/sh\necho hi\n");
        let argv = vec![stub.to_string_lossy().to_string()];
        let res = run_timeout(&argv, dir.to_str().unwrap(), 5, &[]).unwrap();
        assert_eq!(res.exit_code, 0);
        assert!(!res.timed_out);
        assert!(res.pgid > 0);
        cleanup(&dir);
    }

    #[test]
    fn run_timeout_reports_pgid() {
        let dir = scratch_dir("run_timeout_reports_pgid");
        let stub = write_stub(&dir, "sleep.sh", "#!/bin/sh\nsleep 30\n");
        let argv = vec![stub.to_string_lossy().to_string()];
        let res = run_timeout(&argv, dir.to_str().unwrap(), 1, &[]).unwrap();
        assert!(res.timed_out);
        assert_eq!(res.exit_code, -1);
        assert!(res.pgid > 0);
        cleanup(&dir);
    }

    fn proc_state(pid: i64) -> Option<char> {
        let stat = std::fs::read_to_string(format!("/proc/{}/stat", pid)).ok()?;
        // Format: pid (comm) state ...
        let close = stat.rfind(')')?;
        let rest = &stat[close + 1..];
        rest.trim_start().chars().next()
    }

    #[test]
    fn launch_detached_returns_fast_and_logs() {
        let dir = scratch_dir("launch_detached_returns_fast_and_logs");
        let stub = write_stub(
            &dir,
            "organelle-factory",
            "#!/bin/sh\necho detached-hello\nsleep 30\n",
        );
        let log_path = dir.join("detached.log");
        let argv = vec![stub.to_string_lossy().to_string()];
        let start = Instant::now();
        let launch = launch_detached(
            &argv,
            dir.to_str().unwrap(),
            log_path.to_str().unwrap(),
            &[],
        )
        .unwrap();
        let elapsed = start.elapsed();
        assert!(elapsed < Duration::from_secs(5), "launch took {:?}", elapsed);
        assert_eq!(launch.log_path, log_path.to_string_lossy().to_string());
        assert!(Path::new(&format!("/proc/{}", launch.pid)).exists());

        std::thread::sleep(Duration::from_secs(1));
        let log_contents = std::fs::read_to_string(&log_path).unwrap_or_default();
        assert!(
            log_contents.contains("detached-hello"),
            "log contents: {:?}",
            log_contents
        );

        // Kill the whole group. The "--" is REQUIRED for procps-ng /bin/kill.
        let kill_argv = vec![
            "/bin/kill".to_string(),
            "-9".to_string(),
            "--".to_string(),
            format!("-{}", launch.pid),
        ];
        let _ = run_timeout(&kill_argv, "/tmp", 5, &[]);

        let mut gone = false;
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            match proc_state(launch.pid) {
                None => {
                    gone = true;
                    break;
                }
                Some('Z') => {
                    gone = true;
                    break;
                }
                Some(_) => {
                    std::thread::sleep(Duration::from_millis(100));
                }
            }
        }
        assert!(gone, "detached child {} still alive", launch.pid);
        cleanup(&dir);
    }

    #[test]
    fn launch_detached_refuses_non_scheduler() {
        let dir = scratch_dir("launch_detached_refuses_non_scheduler");
        let log_path = dir.join("x.log");
        let res = launch_detached(
            &["cargo".to_string(), "test".to_string()],
            dir.to_str().unwrap(),
            log_path.to_str().unwrap(),
            &[],
        );
        match res {
            Err(ExecutorError::Refused(_)) => {}
            other => panic!("expected Refused, got {:?}", other),
        }
        let res2 = launch_detached(
            &["python3".to_string(), "x.py".to_string()],
            dir.to_str().unwrap(),
            log_path.to_str().unwrap(),
            &[],
        );
        match res2 {
            Err(ExecutorError::Refused(_)) => {}
            other => panic!("expected Refused, got {:?}", other),
        }
        cleanup(&dir);
    }

    #[test]
    fn launch_detached_missing_log_dir_errors() {
        let dir = scratch_dir("launch_detached_missing_log_dir_errors");
        let stub = write_stub(&dir, "organelle-factory", "#!/bin/sh\necho x\n");
        let log_path = dir.join("no-such-dir").join("x.log");
        let argv = vec![stub.to_string_lossy().to_string()];
        let res = launch_detached(
            &argv,
            dir.to_str().unwrap(),
            log_path.to_str().unwrap(),
            &[],
        );
        match res {
            Err(ExecutorError::Spawn(_)) => {}
            other => panic!("expected Spawn, got {:?}", other),
        }
        cleanup(&dir);
    }

    #[test]
    fn membrane_smoke() {
        let o = Executor;
        assert_eq!(o.name(), "executor");
        assert!(matches!(o.layer(), Layer::Global));
        assert!(matches!(o.mutation_class(), MutationClass::ExternalEffect));
        let ins = o.inputs();
        assert_eq!(ins.len(), 1);
        assert_eq!(ins[0].name, "Text");
        let outs = o.outputs();
        assert_eq!(outs.len(), 1);
        assert_eq!(outs[0].name, "Executor");

        let spec = LaunchSpec {
            binary: "/x/organelle-factory".to_string(),
            work_order: "/x/wo.txt".to_string(),
            parallel: 6,
            input_hash: "ab12".to_string(),
            timeout_secs: 1200,
            workdir: "/x/jobs/j1".to_string(),
            providers: "p".to_string(),
            nvidia_model: "m".to_string(),
            nvidia_fast_model: "f".to_string(),
            nvidia_medium_model: "mm".to_string(),
        };
        let req = serde_json::json!({
            "op": "launch_argv",
            "spec": spec,
        });
        let input = TypedValue::new(
            TypeRef::new(Layer::Global, "Text"),
            serde_json::json!(serde_json::to_string(&req).unwrap()),
        );
        let out = o.execute(&[input]).unwrap();
        assert_eq!(out.len(), 1);
        let data: ExecutorData = serde_json::from_value(out[0].data.clone()).unwrap();
        let argv: Vec<String> = serde_json::from_str(&data.json).unwrap();
        assert_eq!(argv[0], "/x/organelle-factory");
        assert_eq!(argv.len(), 11);
    }
}