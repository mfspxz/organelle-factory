// Integration tests for the factory-remediator CLI.
//
// Fixture dirs live under the crate's tests/fixtures-tmp/ (workspace
// disk, removed at test end) — NEVER /tmp (standing order: /tmp is a
// 512MB tmpfs, wiped on restart).
//
// The binary is the real CLI via CARGO_BIN_EXE_factory-remediator.
// Tests cover: the arming matrix, check on a healthy fixture job
// (exit 0), check on a drift fixture (exit 2), and the verify
// subcommand's Tier-1 behaviour. No test arms a real job: the
// --armed-file flag points at a fixture ARMED file.

use std::fs;
use std::path::PathBuf;
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

fn unique_root(tag: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let p = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures-tmp")
        .join(format!("{tag}_{}_{nanos}", std::process::id()));
    fs::create_dir_all(&p).unwrap();
    p
}

fn write(path: &PathBuf, content: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, content).unwrap();
}

/// Minimal fixture job: state.json with 2 units + receipts.
/// `drift`: when true, state says u1 is done while its receipt
/// says test_pass=false (state/receipt disagreement).
fn fixture_job(root: &PathBuf, job: &str, drift: bool) -> PathBuf {
    let jobs_dir = root.join("jobs");
    let job_dir = jobs_dir.join(job);
    fs::create_dir_all(job_dir.join("receipts/units")).unwrap();
    let u1_pass = !drift;
    // receipt_path is ABSOLUTE, as the real factory writes it in
    // state.json: u1 resolves the path verbatim, so a relative path
    // would resolve against the process CWD and false-drift.
    let u1_receipt = job_dir.join("receipts/units/u1.receipt.json");
    let state = format!(
        r#"{{
  "job": "{job}",
  "work_order": "workorder.txt",
  "input_hash": "deadbeef",
  "units": [
    {{"id": "u1", "status": "done", "receipt_path": "{}"}},
    {{"id": "u2", "status": "pending", "receipt_path": null}}
  ]
}}"#,
        u1_receipt.to_string_lossy()
    );
    write(&job_dir.join("state.json"), &state);
    let receipt = format!(
        r#"{{
  "unit_id": "u1", "job": "{job}", "provider": "fixture",
  "test_pass": {u1_pass}, "exit_code": {},
  "elapsed_secs": 1.0,
  "test_tail": ["test result: ok. 1 passed; 0 failed"]
}}"#,
        if u1_pass { 0 } else { 1 }
    );
    write(&job_dir.join("receipts/units/u1.receipt.json"), &receipt);
    write(&job_dir.join("workorder.txt"), "fixture workorder\n");
    job_dir
}

/// Config pointing at the fixture tree. The key path is a fixture
/// key (64 hex chars) so sealing works in tests; ledger.py is the
/// real one — tests assert only on exit codes and stdout JSON, and
/// ledger appends go through u8's real argv path.
fn fixture_config(root: &PathBuf) -> PathBuf {
    let cfg_path = root.join("config.json");
    let key_path = root.join("key.txt");
    write(&key_path, &"ab".repeat(32));
    let state_dir = root.join("state");
    fs::create_dir_all(&state_dir).unwrap();
    let cfg = serde_json::json!({
        "actor": "factory-remediator",
        "jobs_dir": root.join("jobs").to_string_lossy(),
        "factory_root": root.join("factory").to_string_lossy(),
        "state_dir": state_dir.to_string_lossy(),
        "outbox_path": root.join("outbox.jsonl").to_string_lossy(),
        "key_path": key_path.to_string_lossy(),
        "ledger_py": "/home/hatch/ledger/ledger.py",
        "scheduler_binary": root.join("factory/scheduler/target/debug/organelle-factory").to_string_lossy(),
        "worker_binary": root.join("factory/worker/target/debug/factory-worker").to_string_lossy(),
        "verifier_binary": "/home/hatch/workspace/adversarial-loop/verifier/target/debug/adv-verifier",
        "cargo_bin": "/home/hatch/.cargo/bin/cargo",
        "providers": "deepseek",
        "nvidia_model": "nvidia-test",
        "nvidia_fast_model": "nvidia-test",
        "nvidia_medium_model": "nvidia-test",
        "parallel": 2,
        "unit_timeout_secs": 60,
        "stuck_secs": 3600
    });
    write(&cfg_path, &cfg.to_string());
    cfg_path
}

fn run_cli(cfg: &PathBuf, extra: &[&str]) -> (i32, String) {
    let bin = env!("CARGO_BIN_EXE_factory-remediator");
    let mut cmd = Command::new(bin);
    cmd.arg("--config").arg(cfg);
    cmd.args(extra);
    let out = cmd.output().expect("CLI failed to spawn");
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    (out.status.code().unwrap_or(-1), stdout)
}

#[test]
fn arming_matrix() {
    let root = unique_root("arming");
    let _job = fixture_job(&root, "job-a", false);
    let cfg = fixture_config(&root);

    // 1. No --armed flag -> dry-run.
    let (code, out) = run_cli(&cfg, &["check", "--job", "job-a"]);
    assert!(out.contains("\"mode\":\"dry-run\""), "stdout: {out}");
    assert!(code == 0 || code == 2, "code {code}");

    // 2. --armed WITHOUT an ARMED file -> still dry-run.
    let (code, out) = run_cli(&cfg, &["--armed", "check", "--job", "job-a"]);
    assert!(out.contains("\"mode\":\"dry-run\""), "stdout: {out}");
    assert!(code == 0 || code == 2, "code {code}");

    // 3. --armed + fixture ARMED file -> armed.
    let armed_file = root.join("ARMED");
    write(&armed_file, "fixture arming for the arming-matrix test\n");
    let (code, out) = run_cli(
        &cfg,
        &[
            "--armed",
            "--armed-file",
            armed_file.to_str().unwrap(),
            "check",
            "--job",
            "job-a",
        ],
    );
    assert!(out.contains("\"mode\":\"armed\""), "stdout: {out}");
    assert!(code == 0 || code == 2, "code {code}");

    fs::remove_dir_all(&root).unwrap();
}

#[test]
fn check_healthy_job_exits_zero() {
    let root = unique_root("healthy");
    // Healthy = all done, receipts agree. Build it by hand: both
    // units done with passing receipts. receipt_path is ABSOLUTE,
    // as the real factory writes it (u1 resolves it verbatim).
    let jobs_dir = root.join("jobs");
    let job_dir = jobs_dir.join("job-ok");
    fs::create_dir_all(job_dir.join("receipts/units")).unwrap();
    let r1 = job_dir.join("receipts/units/u1.receipt.json");
    let r2 = job_dir.join("receipts/units/u2.receipt.json");
    write(
        &job_dir.join("state.json"),
        &format!(
            r#"{{"job": "job-ok", "work_order": "workorder.txt", "input_hash": "x",
            "units": [
              {{"id": "u1", "status": "done", "receipt_path": "{}"}},
              {{"id": "u2", "status": "done", "receipt_path": "{}"}}
            ]}}"#,
            r1.to_string_lossy(),
            r2.to_string_lossy()
        ),
    );
    for u in ["u1", "u2"] {
        write(
            &job_dir.join(format!("receipts/units/{u}.receipt.json")),
            &format!(
                r#"{{"unit_id": "{u}", "job": "job-ok", "provider": "fixture",
                    "test_pass": true, "exit_code": 0, "elapsed_secs": 1.0,
                    "test_tail": ["test result: ok. 1 passed; 0 failed"]}}"#
            ),
        );
    }
    write(&job_dir.join("workorder.txt"), "fixture\n");
    let cfg = fixture_config(&root);
    let (code, out) = run_cli(&cfg, &["check", "--job", "job-ok"]);
    assert_eq!(code, 0, "stdout: {out}");
    assert!(out.contains("all done"), "stdout: {out}");
    fs::remove_dir_all(&root).unwrap();
}

#[test]
fn check_drift_job_exits_two() {
    let root = unique_root("drift");
    let _job = fixture_job(&root, "job-drift", true);
    let cfg = fixture_config(&root);
    let (code, out) = run_cli(&cfg, &["check", "--job", "job-drift"]);
    assert_eq!(code, 2, "stdout: {out}");
    assert!(out.contains("drift"), "stdout: {out}");
    fs::remove_dir_all(&root).unwrap();
}

#[test]
fn verify_missing_worktree_is_not_a_pass() {
    let root = unique_root("verify");
    let _job = fixture_job(&root, "job-v", false);
    let cfg = fixture_config(&root);
    // No worktree exists under the fixture factory root, so verify
    // must fail loudly (exit 2), never claim a pass.
    let (code, out) = run_cli(&cfg, &["verify", "--job", "job-v", "--unit", "u1"]);
    assert_eq!(code, 2, "stdout: {out}");
    assert!(
        out.contains("worktree missing") || out.contains("verify failed"),
        "stdout: {out}"
    );
    fs::remove_dir_all(&root).unwrap();
}

/// Dummy scheduler/worker binaries (empty files at the config
/// paths) so u3::liveness canonicalization succeeds. No live
/// scheduler runs, so the job reads as dead-scheduler.
fn dummy_binaries(root: &PathBuf) {
    write(
        &root.join("factory/scheduler/target/debug/organelle-factory"),
        "",
    );
    write(
        &root.join("factory/worker/target/debug/factory-worker"),
        "",
    );
}

/// Fixture job with a dead scheduler + a drift: u1 done WITHOUT a
/// receipt (done_without_receipt) + u2 pending (non-terminal).
/// Also creates the shared target dir so the overlay probe is
/// clean (no UNKNOWN-probe alert).
fn fixture_job_dead_scheduler(root: &PathBuf, job: &str) -> PathBuf {
    let jobs_dir = root.join("jobs");
    let job_dir = jobs_dir.join(job);
    fs::create_dir_all(job_dir.join("receipts/units")).unwrap();
    write(
        &job_dir.join("state.json"),
        &format!(
            r#"{{"job": "{job}", "work_order": "workorder.txt", "input_hash": "x",
            "units": [
              {{"id": "u1", "status": "done", "receipt_path": null}},
              {{"id": "u2", "status": "pending", "receipt_path": null}}
            ]}}"#
        ),
    );
    write(&job_dir.join("workorder.txt"), "fixture\n");
    fs::create_dir_all(root.join("factory").join("shared-target").join(job)).unwrap();
    dummy_binaries(root);
    job_dir
}

/// Pre-seed repairs.json with (ts, kind) marks for one job.
fn seed_repairs(root: &PathBuf, job: &str, marks: &[(i64, &str)]) {
    let repairs: Vec<serde_json::Value> = marks
        .iter()
        .map(|(ts, kind)| {
            serde_json::json!({"ts": ts, "kind": kind, "unit": null})
        })
        .collect();
    let counters = serde_json::json!({
        "jobs": { job: {"repairs": repairs, "redispatches": [], "kills": []} }
    });
    write(&root.join("state/repairs.json"), &counters.to_string());
}

fn now_unix() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

#[test]
fn check_backoff_reported() {
    // WO-CR-09: 1 repair 100s ago (backoff 300s, 200s remaining)
    // + dead scheduler + drift -> the plan is a backoff
    // AlertParent, NOT a relaunch.
    let root = unique_root("backoff");
    let _job = fixture_job_dead_scheduler(&root, "job-bo");
    let cfg = fixture_config(&root);
    seed_repairs(&root, "job-bo", &[(now_unix() - 100, "relaunch")]);
    let (code, out) = run_cli(&cfg, &["check", "--job", "job-bo"]);
    assert_eq!(code, 2, "stdout: {out}");
    assert!(out.contains("backoff"), "stdout: {out}");
    assert!(out.contains("AlertParent"), "stdout: {out}");
    assert!(!out.contains("plan Relaunch"), "stdout: {out}");
    fs::remove_dir_all(&root).unwrap();
}

#[test]
fn check_half_open_probe_reported() {
    // WO-CR-09: 3 repairs 22,000s ago (budget exhausted, but the
    // 6h half-open cooldown has elapsed) + dead scheduler + drift
    // -> the plan is [Reconcile, Relaunch] flagged as a
    // half-open probe.
    let root = unique_root("halfopen");
    let _job = fixture_job_dead_scheduler(&root, "job-ho");
    let cfg = fixture_config(&root);
    let old = now_unix() - 22_000;
    seed_repairs(
        &root,
        "job-ho",
        &[(old, "relaunch"), (old, "relaunch"), (old, "reconcile")],
    );
    let (code, out) = run_cli(&cfg, &["check", "--job", "job-ho"]);
    assert_eq!(code, 2, "stdout: {out}");
    assert!(out.contains("half-open"), "stdout: {out}");
    assert!(out.contains("plan Relaunch"), "stdout: {out}");
    fs::remove_dir_all(&root).unwrap();
}
