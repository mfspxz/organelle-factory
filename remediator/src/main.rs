//! factory-remediator — thin CLI over the factory-built units u1-u8.
//!
//! Lane-written (NOT a factory unit). Step5-route lucidota-route-cli
//! precedent: all detection/repair logic lives in the units; this
//! binary is IO plumbing only — arg parsing, key loading in-process
//! (never printed, never logged, never passed on a command line),
//! receipt sealing + ledger + outbox append, subprocess wiring, and
//! the scheduler kill (the ONLY kill in the system, WO-CR-02 guarded).
//!
//! Commands: check --job <name> | sweep | repair --job <name> |
//! verify --job <name> --unit <id> | daemon. (verify is a lane
//! addition beyond SPEC §8's list: it exposes the D6 Tier-1+Tier-2
//! receipt verification so the test lane can invoke it directly.)
//!
//! check/sweep detect + plan + report; they NEVER execute repairs,
//! even armed — execution is `repair` only. repair executes the
//! planner's actions ONLY when armed (BOTH --armed AND the ARMED
//! file ~/workspace/factory-remediator/ARMED); otherwise it plans
//! and reports exactly like check.
//!
//! Exit codes (SPEC §8): 0 healthy / nothing to do; 2 repair
//! needed / performed / alert raised (the eventd fire_on_exit
//! value); 1 agent error (config unreadable, key missing in armed
//! mode, bad args — fail-closed, no repairs attempted); 3 guard
//! failure (daemon mode only).
//!
//! stdout carries ONE machine-readable result line, written with
//! an ignored error (the eventd stdout-panic lesson: a quota
//! failure degrades to a missing line, never a panic). Progress
//! goes to state/remediator.log.
//!
//! WO-CR-02 (COMPONENT-RESEARCH.md F-1, HIGH): the scheduler runs
//! in its LAUNCHER's process group (factory_lane.py Popen without
//! start_new_session; scheduler main.rs never setsid's), so a
//! blind kill(-pgid) would kill the launcher's whole group. The
//! kill path (kill_scheduler_guarded) verifies pgid == pid before
//! any group kill, kills pid-only otherwise, enumerates live
//! workers for the job, kills their groups, and bounded-waits 60s
//! before any relaunch. VERIFIED already-done by the rework lane
//! (WO-CR-02 disposition: verified, not re-implemented).
//!
//! WO-CR-01 (u8 group kill on timeout): ExecResult carries the
//! child pgid (rework u8); this CLI kills (-pgid, SIGKILL) when
//! run_timeout reports timed_out (run_guarded). The child is its
//! own group leader by construction, so the WO-CR-02 guard is
//! satisfied by construction here.
//!
//! WO-CR-03: relaunch is DETACHED (u8 launch_detached) with stdio
//! to <job>/scheduler.log; the pid + launch time are recorded in
//! repairs.json. WO-CR-04: the CLI maintains the §3 ledgers
//! (proc-snapshot, receipt-hashes, target-sizes) each scan.
//! WO-CR-05: scheduler liveness is PER-JOB (exe-link identity +
//! cmdline --workdir attribution); unattributed schedulers are
//! UNKNOWN. WO-CR-08: startup chain audit + torn-tail handling +
//! spool-then-append receipts + ledger chain-head checkpoint.
//! WO-CR-09: sliding 24h budget (already), success decay on job
//! completion, half-open probe via the planner, separate
//! startup-death budget. WO-CR-10: FreeTargets largest-first
//! selection + re-probe between plan steps, D2 120s quiescence
//! grace, dead-pid tmp sweeper, absolute binary resolution,
//! caller-side python3/git sub-rule enforcement, dir fsync in
//! atomic_write_file.

use factory_remediator::{u1, u2, u3, u4, u5, u6, u7, u8};
use serde::Deserialize;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::Write;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const ACTOR: &str = "factory-remediator";
const MAX_FREE_BYTES_PER_JOB: u64 = 500 * 1024 * 1024;
const WORKER_EXIT_WAIT_SECS: u64 = 60;
const KILL_GRACE_SECS: u64 = 10;
/// A scheduler that dies within this long of its launch died in
/// the startup phase (WO-CR-09, supervisord startsecs analog).
const STARTUP_SECS: i64 = 300;
/// D2 quiescence grace (WO-CR-10): a running_with_receipt drift
/// whose receipt is younger than this is the normal completion
/// transient, not drift.
const QUIESCENCE_SECS: i64 = 120;
/// A tmp file must be at least this old before the sweeper deletes
/// it (pid-reuse guard, SPEC §5.9).
const TMP_SWEEP_MIN_AGE_SECS: i64 = 60;
/// FM-5 wipe signal: a target dir losing more than half its bytes
/// between sweeps with no remediator free-action on record.
const WIPE_DROP_NUM: u64 = 1;
const WIPE_DROP_DEN: u64 = 2;

#[derive(Debug, Deserialize, Default)]
struct Config {
    actor: String,
    jobs_dir: String,
    factory_root: String,
    scheduler_binary: String,
    worker_binary: String,
    verifier_binary: String,
    key_path: String,
    state_dir: String,
    outbox_path: String,
    ledger_py: String,
    providers: String,
    nvidia_model: String,
    nvidia_fast_model: String,
    nvidia_medium_model: String,
    cargo_bin: String,
    parallel: i64,
    unit_timeout_secs: i64,
    stuck_secs: i64,
}

fn die(msg: &str) -> ! {
    eprintln!("ERROR: {msg}");
    std::process::exit(1);
}

fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// RFC3339 UTC from unix seconds (civil-from-days, Howard Hinnant).
/// No chrono in the dep set; this is std-only date math.
fn rfc3339_now() -> String {
    let secs = unix_now();
    let days = secs.div_euclid(86400);
    let tod = secs.rem_euclid(86400);
    let (hh, mm, ss) = (tod / 3600, (tod % 3600) / 60, tod % 60);
    let z = days + 719468;
    let era = z.div_euclid(146097);
    let doe = z.rem_euclid(146097);
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!("{y:04}-{m:02}-{d:02}T{hh:02}:{mm:02}:{ss:02}Z")
}

/// Read the 32-byte HS256 authority key (64 hex chars in the key file).
/// Never logs the value. Fails closed when missing/malformed.
/// Path comes from config, never a guessed default (SPEC §8).
fn read_sig_key(path: &str) -> Result<Vec<u8>, String> {
    let t = fs::read_to_string(path)
        .map_err(|_| format!("key unavailable: {path} (file missing or unreadable)"))?;
    let t = t.trim().to_string();
    if t.len() != 64 || !t.chars().all(|c| c.is_ascii_hexdigit()) {
        return Err("authority key malformed (want 64 hex chars)".to_string());
    }
    let mut k = Vec::with_capacity(32);
    for i in 0..32 {
        let b = u8::from_str_radix(&t[2 * i..2 * i + 2], 16)
            .map_err(|_| "authority key malformed".to_string())?;
        k.push(b);
    }
    Ok(k)
}

/// Append one progress line to the state-dir log. Best-effort: a
/// failed log write never fails the run (and never panics).
fn log_line(state_dir: &str, msg: &str) {
    let path = format!("{state_dir}/remediator.log");
    if let Ok(mut f) = fs::OpenOptions::new().create(true).append(true).open(&path) {
        let _ = writeln!(f, "{} {}", rfc3339_now(), msg);
    }
}

/// The single machine-readable stdout result line. Errors ignored
/// (eventd stdout-panic lesson).
fn emit_result(value: &serde_json::Value) {
    let line = serde_json::to_string(value).unwrap_or_else(|_| "{\"error\":\"serialize\"}".to_string());
    let _ = writeln!(std::io::stdout(), "{line}");
    let _ = std::io::stdout().flush();
}

/// Last seal in the receipt log, or GENESIS for an empty/missing log.
fn chain_head(log_path: &str) -> String {
    let Ok(text) = fs::read_to_string(log_path) else {
        return "GENESIS".to_string();
    };
    let mut head = "GENESIS".to_string();
    for line in text.lines() {
        if line.trim().is_empty() {
            continue;
        }
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(line) {
            if let Some(s) = v.get("seal").and_then(|s| s.as_str()) {
                head = s.to_string();
            }
        }
    }
    head
}

/// Append one line to the receipt log: a single O_APPEND write +
/// fsync + read-back of the last line (WO-CR-08 append discipline).
/// A write that is not read-back-verified is NOT a successful write.
fn append_receipt_line(log_path: &str, line: &str) -> Result<(), String> {
    let bytes = format!("{line}\n");
    {
        let mut f = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(log_path)
            .map_err(|e| format!("cannot open receipt log: {e}"))?;
        f.write_all(bytes.as_bytes())
            .map_err(|e| format!("cannot append receipt: {e}"))?;
        f.sync_all()
            .map_err(|e| format!("cannot fsync receipt log: {e}"))?;
    }
    let text =
        fs::read_to_string(log_path).map_err(|e| format!("cannot read back receipt log: {e}"))?;
    let last = text
        .lines()
        .rev()
        .find(|l| !l.trim().is_empty())
        .unwrap_or("");
    if last != line {
        return Err("receipt read-back mismatch".to_string());
    }
    Ok(())
}

fn spool_dir(state_dir: &str) -> String {
    format!("{state_dir}/spool")
}

fn spool_path(state_dir: &str, claim_id: &str) -> String {
    // claim_id is a hex sha256 (safe in a filename); sanitize anyway.
    let safe: String = claim_id
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect();
    format!("{}/{safe}.json", spool_dir(state_dir))
}

/// Seal one R1 repair receipt (u6) and append it to receipts.jsonl.
/// Spool-then-append (WO-CR-08): the envelope is written to the
/// spool BEFORE the append, so a failed append leaves a record the
/// next startup drains. claim_id = canonical id of the payload
/// (content-addressed).
fn seal_receipt(
    cfg: &Config,
    key: &[u8],
    status: &str,
    payload: serde_json::Value,
) -> Result<serde_json::Value, String> {
    let claim_id = u6::canonical_id(&payload).map_err(|e| e.to_string())?;
    let log_path = format!("{}/receipts.jsonl", cfg.state_dir);
    let prev = chain_head(&log_path);
    let env = u6::wrap(&cfg.actor, &claim_id, status, &payload, &prev, &rfc3339_now(), key)
        .map_err(|e| e.to_string())?;
    let line = serde_json::to_string(&env).map_err(|e| e.to_string())?;
    let _ = fs::create_dir_all(spool_dir(&cfg.state_dir));
    let sp = spool_path(&cfg.state_dir, &claim_id);
    atomic_write_file(&sp, &line).map_err(|e| format!("cannot spool receipt: {e}"))?;
    if let Err(e) = append_receipt_line(&log_path, &line) {
        return Err(format!("{e} (envelope spooled at {sp})"));
    }
    let _ = fs::remove_file(&sp);
    serde_json::to_value(&env).map_err(|e| e.to_string())
}

/// Drain the spool: re-seal each spooled envelope against the
/// CURRENT chain head (the payload is unchanged — only
/// prev_hash/sig/seal refresh) and append it. Unparseable spool
/// files are left in place + reported (never deleted: they are
/// evidence). Returns (drained, left).
fn drain_spool(cfg: &Config, key: &[u8]) -> (usize, Vec<String>) {
    let dir = spool_dir(&cfg.state_dir);
    let Ok(rd) = fs::read_dir(&dir) else {
        return (0, Vec::new());
    };
    let mut names: Vec<String> = rd
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.ends_with(".json"))
        .collect();
    names.sort();
    let log_path = format!("{}/receipts.jsonl", cfg.state_dir);
    let mut drained = 0usize;
    let mut left: Vec<String> = Vec::new();
    for name in names {
        let path = format!("{dir}/{name}");
        let parsed: Option<u6::Envelope> = fs::read_to_string(&path)
            .ok()
            .and_then(|t| serde_json::from_str(&t).ok());
        let Some(old) = parsed else {
            left.push(name);
            continue;
        };
        let prev = chain_head(&log_path);
        let re = u6::wrap(
            &old.actor,
            &old.claim_id,
            &old.status,
            &old.payload,
            &prev,
            &old.ts,
            key,
        );
        let Ok(env) = re else {
            left.push(name);
            continue;
        };
        let Ok(line) = serde_json::to_string(&env) else {
            left.push(name);
            continue;
        };
        match append_receipt_line(&log_path, &line) {
            Ok(()) => {
                let _ = fs::remove_file(&path);
                drained += 1;
            }
            Err(_) => left.push(name),
        }
    }
    (drained, left)
}

struct AuditOutcome {
    /// "ok" | "torn-tail-truncated" | "corrupt" | "missing-first-run"
    /// | "missing-non-first-run"
    status: String,
    detail: String,
    /// False means: do NOT seal onto this chain this invocation.
    sealed_ok: bool,
}

/// Startup chain audit (WO-CR-08, Foremerge's paged audit ported).
/// Parses every line as an Envelope, runs u6 verify_chain (when a
/// key is available), and handles the torn tail: a partial last
/// line (quota-interrupted append) is truncated WITH A RECORD and
/// the chain continues from the last good seal. A corrupt middle
/// line, a chain break, or a missing log on a non-first run is
/// fail-closed (sealed_ok=false) — no new seals on a broken chain.
fn audit_chain(cfg: &Config, key: Option<&[u8]>) -> AuditOutcome {
    let log_path = format!("{}/receipts.jsonl", cfg.state_dir);
    let Ok(text) = fs::read_to_string(&log_path) else {
        // Missing log. A spool with envelopes means seals were
        // attempted but the append failed — the spool IS the
        // chain's backup, and the drain re-seals it onto a fresh
        // GENESIS (recovery, not loss).
        let spool_has_envelopes = fs::read_dir(spool_dir(&cfg.state_dir))
            .map(|rd| {
                rd.flatten().any(|e| {
                    e.file_name().to_string_lossy().ends_with(".json")
                })
            })
            .unwrap_or(false);
        if spool_has_envelopes {
            return AuditOutcome {
                status: "missing-spool-recovery".to_string(),
                detail: "receipts.jsonl missing but the spool holds envelopes: the drain re-seals them onto GENESIS".to_string(),
                sealed_ok: true,
            };
        }
        // repairs.json means armed repairs were recorded — and
        // every armed repair seals a receipt (armed runs require
        // a key; a failed seal leaves a spool file, handled
        // above). Repairs on record with no receipt log and no
        // spool is chain loss, never a silent GENESIS.
        // remediator.log is deliberately NOT a signal: every
        // invocation writes it, including runs that never sealed
        // anything (an UNKNOWN-liveness scan seals no receipt).
        let prior = std::path::Path::new(&counters_path(&cfg.state_dir)).exists();
        if prior {
            return AuditOutcome {
                status: "missing-non-first-run".to_string(),
                detail: "receipts.jsonl missing but repairs.json exists (armed repairs on record) — chain loss, never silent GENESIS".to_string(),
                sealed_ok: false,
            };
        }
        return AuditOutcome {
            status: "missing-first-run".to_string(),
            detail: "no receipts.jsonl and no prior repairs: first run, GENESIS is legitimate".to_string(),
            sealed_ok: true,
        };
    };
    let lines: Vec<&str> = text.lines().collect();
    let nonempty: Vec<(usize, &str)> = lines
        .iter()
        .enumerate()
        .filter(|(_, l)| !l.trim().is_empty())
        .map(|(i, l)| (i, *l))
        .collect();
    if nonempty.is_empty() {
        return AuditOutcome {
            status: "ok".to_string(),
            detail: "receipt log exists but is empty: GENESIS".to_string(),
            sealed_ok: true,
        };
    }
    // First unparseable line, if any.
    let mut first_bad: Option<usize> = None;
    let mut envs: Vec<u6::Envelope> = Vec::new();
    for (idx, (line_no, line)) in nonempty.iter().enumerate() {
        match serde_json::from_str::<u6::Envelope>(line) {
            Ok(e) => envs.push(e),
            Err(_) => {
                first_bad = Some(idx);
                let _ = line_no;
                break;
            }
        }
    }
    if let Some(bad_idx) = first_bad {
        if bad_idx == nonempty.len() - 1 {
            // Torn tail: the ONLY bad line is the last one. Truncate
            // to the last good line (atomic rewrite — the file is
            // small) and continue from the last good seal. The
            // caller records the truncation (ledger + outbox).
            let good_lines: Vec<&str> = nonempty[..bad_idx].iter().map(|(_, l)| *l).collect();
            let mut rebuilt = String::new();
            for l in &good_lines {
                rebuilt.push_str(l);
                rebuilt.push('\n');
            }
            let byte_offset = text.len() - nonempty[bad_idx].1.len() - 1;
            if atomic_write_file(&log_path, &rebuilt).is_err() {
                return AuditOutcome {
                    status: "corrupt".to_string(),
                    detail: "torn tail found but the truncation rewrite failed".to_string(),
                    sealed_ok: false,
                };
            }
            // Verify the truncated chain before declaring it sound.
            if let Some(k) = key {
                if let Err(e) = u6::verify_chain(&envs, k) {
                    return AuditOutcome {
                        status: "corrupt".to_string(),
                        detail: format!("torn tail truncated, but the remaining chain fails verify: {e}"),
                        sealed_ok: false,
                    };
                }
            }
            return AuditOutcome {
                status: "torn-tail-truncated".to_string(),
                detail: format!(
                    "torn last line truncated at byte offset {byte_offset}; chain continues from the last good seal"
                ),
                sealed_ok: true,
            };
        }
        return AuditOutcome {
            status: "corrupt".to_string(),
            detail: format!(
                "receipt log line {} (0-based, non-empty lines) is not a valid envelope — middle corruption, not a torn tail",
                bad_idx
            ),
            sealed_ok: false,
        };
    }
    if let Some(k) = key {
        if let Err(e) = u6::verify_chain(&envs, k) {
            return AuditOutcome {
                status: "corrupt".to_string(),
                detail: format!("chain verify failed: {e}"),
                sealed_ok: false,
            };
        }
    }
    AuditOutcome {
        status: "ok".to_string(),
        detail: format!(
            "chain audit ok ({} envelopes{})",
            envs.len(),
            if key.is_some() { ", verify_chain passed" } else { ", structural only (no key)" }
        ),
        sealed_ok: true,
    }
}

/// Append one eventd outbox line (SPEC §7: direct append is the only
/// working emit path — the daemon's stdin is closed). The id is
/// 128-bit hex from pid + nanos + a counter, hashed (no RNG crate).
fn outbox_append(cfg: &Config, kind: &str, exit_code: i64, output: &str) -> Result<(), String> {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let raw = format!("{}-{}-{}", std::process::id(), nanos, output.len());
    let id = u6::sha256_hex(raw.as_bytes());
    let line = u6::outbox_line(&id, &rfc3339_now(), kind, exit_code, output);
    let mut f = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&cfg.outbox_path)
        .map_err(|e| format!("cannot open outbox: {e}"))?;
    writeln!(f, "{line}").map_err(|e| format!("cannot append outbox: {e}"))?;
    Ok(())
}

/// Resolve an allowlisted binary to an ABSOLUTE path before spawn
/// (WO-CR-10): argv[0]'s file name is what u8's allowlist checks,
/// and PATH-based resolution means a binary named `cargo` earlier
/// in PATH wins. The PARENT DIRECTORY is canonicalized (pinning
/// the location — no PATH shadowing) but the FILE NAME is
/// preserved, never canonicalized through: the file name is
/// significant — ~/.cargo/bin/cargo is a symlink to rustup, and
/// canonicalizing it makes the proxy run `rustup test` instead
/// of `cargo test` (exit 1; found by the D6 re-verification,
/// 2026-11-20). A binary that cannot be resolved is refused,
/// never spawned by bare name.
fn resolve_binary(argv0: &str) -> Result<String, String> {
    let (dir, name): (String, String) = if argv0.contains('/') {
        let p = std::path::Path::new(argv0);
        let name = p
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_string();
        let parent = p
            .parent()
            .map(|d| d.to_string_lossy().into_owned())
            .unwrap_or_else(|| ".".to_string());
        (parent, name)
    } else {
        let path = std::env::var("PATH").unwrap_or_default();
        let mut found = None;
        for d in path.split(':') {
            if d.is_empty() {
                continue;
            }
            let cand = format!("{d}/{argv0}");
            if std::path::Path::new(&cand).is_file() {
                found = Some((d.to_string(), argv0.to_string()));
                break;
            }
        }
        found.ok_or_else(|| format!("binary not found on PATH: {argv0}"))?
    };
    if name.is_empty() {
        return Err(format!("cannot resolve binary {argv0}: empty file name"));
    }
    let canon_dir =
        fs::canonicalize(&dir).map_err(|e| format!("cannot resolve binary {argv0}: {e}"))?;
    let resolved = canon_dir.join(&name);
    if !resolved.is_file() {
        return Err(format!("binary not found on PATH: {argv0}"));
    }
    Ok(resolved.to_string_lossy().into_owned())
}

/// Caller-side sub-rules u8 cannot enforce (it checks the binary
/// name only): python3 is ledger.py-only, git is rev-parse HEAD
/// only. Enforced here, before every spawn.
fn check_caller_rules(argv: &[String]) -> Result<(), String> {
    if argv.is_empty() {
        return Err("refused: empty command".to_string());
    }
    let name = argv[0].rsplit('/').next().unwrap_or("");
    match name {
        "python3" => {
            if argv.get(1).map(|s| s.ends_with("ledger.py")) != Some(true) {
                return Err("refused: python3 is ledger.py-only".to_string());
            }
        }
        "git" => {
            if !(argv.len() == 5
                && argv[1] == "-C"
                && argv[3] == "rev-parse"
                && argv[4] == "HEAD")
            {
                return Err("refused: git is rev-parse HEAD only".to_string());
            }
        }
        _ => {}
    }
    Ok(())
}

/// The CLI's ONLY spawn path for run-to-completion commands:
/// allowlist gate + caller-side sub-rules + absolute binary
/// resolution + u8 run_timeout + the WO-CR-01 group kill on
/// timeout. Every u8::run_timeout call in this file goes through
/// here — no direct spawns elsewhere (launch_detached is the
/// separate detached path).
fn run_guarded(
    argv: &[String],
    cwd: &str,
    timeout_secs: i64,
    env: &[(String, String)],
) -> Result<u8::ExecResult, String> {
    u8::check_command_allowed(argv).map_err(|e| e.to_string())?;
    check_caller_rules(argv)?;
    let mut resolved = argv.to_vec();
    resolved[0] = resolve_binary(&argv[0])?;
    let res = u8::run_timeout(&resolved, cwd, timeout_secs, env).map_err(|e| e.to_string())?;
    if res.timed_out && res.pgid > 0 {
        kill_timed_out_group(res.pgid);
    }
    Ok(res)
}

/// Append one ledger entry via u8 (argv, never a shell string).
/// Verifies the append from ledger.py's stdout (`ok seq=... id=...`).
fn ledger_append(cfg: &Config, entry: serde_json::Value) -> Result<String, String> {
    let entry_str = serde_json::to_string(&entry).map_err(|e| e.to_string())?;
    let argv = vec![
        "python3".to_string(),
        cfg.ledger_py.clone(),
        entry_str,
    ];
    // Caller-side rule (u8 checks the binary name only): argv[1] must
    // end in ledger.py.
    if !cfg.ledger_py.ends_with("ledger.py") {
        return Err("refused: ledger path does not end in ledger.py".to_string());
    }
    let res = run_guarded(&argv, &cfg.state_dir, 60, &[])?;
    if res.timed_out {
        return Err("ledger append timed out".to_string());
    }
    for line in res.stdout_tail.iter().chain(res.stderr_tail.iter()) {
        if line.starts_with("ok seq=") {
            return Ok(line.clone());
        }
    }
    Err(format!(
        "ledger append unverified (exit {}): {}",
        res.exit_code,
        res.stderr_tail.join(" | ")
    ))
}

// --- repair counters (SPEC §5 bounds accounting) ---------------------

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, Default)]
struct RepairMark {
    ts: i64,
    kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    unit: Option<String>,
}

/// A substantive Tier-2 verifier reject recorded durably
/// (SPEC §5.6, D-4): the unit was marked failed, and the next
/// scan re-dispatches it as class `verify_reject` — but ONLY
/// while the unit's current receipt still hashes to the recorded
/// sha (a fresh receipt supersedes the reject). `reasons` is the
/// verifier's tier1/tier2 detail copied verbatim. The record is
/// CONSUMED by the ResetUnit that re-dispatches the unit.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct VerifyReject {
    receipt_sha: String,
    reasons: String,
    ts: i64,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, Default)]
struct JobCounters {
    #[serde(default)]
    repairs: Vec<RepairMark>,
    #[serde(default)]
    redispatches: Vec<String>,
    #[serde(default)]
    kills: Vec<i64>,
    /// Substantive verifier rejects by unit id (D-4): the
    /// receipt sha + verbatim reasons + time of the reject.
    /// Consumed (deleted) by the ResetUnit that re-dispatches
    /// the unit; a job that completes wipes the whole counters
    /// entry (success decay).
    #[serde(default)]
    verify_rejects: HashMap<String, VerifyReject>,
    /// Unix time of the last scheduler launch BY THE REMEDIATOR
    /// for this job (WO-CR-03/09: feeds the startup-death
    /// computation; None when the remediator never launched it).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    scheduler_launched_ts: Option<i64>,
    /// Pid of the last remediator-launched scheduler.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    scheduler_launch_pid: Option<i64>,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, Default)]
struct Counters {
    #[serde(default)]
    jobs: HashMap<String, JobCounters>,
}

fn counters_path(state_dir: &str) -> String {
    format!("{state_dir}/repairs.json")
}

fn load_counters(state_dir: &str) -> Counters {
    let Ok(text) = fs::read_to_string(counters_path(state_dir)) else {
        return Counters::default();
    };
    serde_json::from_str(&text).unwrap_or_default()
}

/// Atomic write: temp file in the same dir + fsync + rename +
/// DIRECTORY fsync + read-back verify (the u7/state.rs shape +
/// the fsync(2) dir-entry rule — never truncate-write).
fn atomic_write_file(path: &str, content: &str) -> Result<(), String> {
    let tmp = format!("{path}.tmp-{}", std::process::id());
    {
        let mut f = fs::File::create(&tmp).map_err(|e| format!("create tmp: {e}"))?;
        f.write_all(content.as_bytes())
            .map_err(|e| format!("write tmp: {e}"))?;
        f.sync_all().map_err(|e| format!("fsync tmp: {e}"))?;
    }
    if let Err(e) = fs::rename(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        return Err(format!("rename: {e}"));
    }
    // Directory fsync (WO-CR-10 §e): a file fsync does not
    // necessarily make the directory entry durable.
    if let Some(parent) = std::path::Path::new(path).parent() {
        if let Ok(dir) = fs::File::open(parent) {
            dir.sync_all().map_err(|e| format!("fsync dir: {e}"))?;
        }
    }
    let back = fs::read_to_string(path).map_err(|e| format!("read-back: {e}"))?;
    if back != content {
        return Err("read-back mismatch".to_string());
    }
    Ok(())
}

fn save_counters(state_dir: &str, counters: &Counters) -> Result<(), String> {
    let text = serde_json::to_string_pretty(counters).map_err(|e| e.to_string())?;
    atomic_write_file(&counters_path(state_dir), &format!("{text}\n"))
}

fn count_24h(marks: &[RepairMark], now: i64) -> i64 {
    marks.iter().filter(|m| now - m.ts < 86400).count() as i64
}

fn count_kills_24h(kills: &[i64], now: i64) -> i64 {
    kills.iter().filter(|t| now - **t < 86400).count() as i64
}

/// The job's most recent repair timestamp (any age — the backoff
/// compares now - t, so an old repair yields no backoff). None
/// when the job has never been repaired.
fn last_repair_ts(jc: &JobCounters) -> Option<i64> {
    jc.repairs.iter().map(|m| m.ts).max()
}

/// Startup-phase deaths in the sliding 24h window (WO-CR-09: the
/// SEPARATE startup budget — marks with kind "relaunch-startup").
fn count_startup_deaths_24h(jc: &JobCounters, now: i64) -> i64 {
    jc.repairs
        .iter()
        .filter(|m| m.kind == "relaunch-startup" && now - m.ts < 86400)
        .count() as i64
}

/// Whether the job's scheduler died in its startup phase: the
/// remediator launched it within STARTUP_SECS and it is dead now
/// (it died sometime between launch and now, both inside the
/// window). Lane-launched schedulers (no launch record) are
/// running-phase by default — unknown stays unknown.
fn startup_death(jc: &JobCounters, now: i64, scheduler_alive: bool) -> bool {
    !scheduler_alive
        && jc
            .scheduler_launched_ts
            .map(|t| now - t < STARTUP_SECS)
            .unwrap_or(false)
}

/// D-5: a unit has a LIVE verify_reject record when a reject is
/// recorded for it AND its recorded receipt sha still matches the
/// current receipt bytes (a fresh receipt supersedes the reject).
/// The single definition of "live reject", used by the scan loop
/// (verify_reject classification) and by the Reconcile arm (skip
/// rejected units). A missing/unreadable receipt is NOT live —
/// fail-closed: no exemption without evidence.
fn live_verify_reject(jc: &JobCounters, unit: &str, receipt_path: &str) -> bool {
    match jc.verify_rejects.get(unit) {
        Some(rec) => match fs::read(receipt_path) {
            Ok(bytes) => u6::sha256_hex(&bytes) == rec.receipt_sha,
            Err(_) => false,
        },
        None => false,
    }
}

// --- /proc scan for the kill path (WO-CR-02) -------------------------
//
// u3's ProcInfo carries pid/exe/cmdline/cpu_ticks only — no ppid, no
// pgrp. The WO-CR-02 guard NEEDS pgrp (pgid == pid check) and ppid
// (worker attribution while the scheduler lives), so the kill path
// reads /proc directly here, in the CLI. General liveness still goes
// through u3; this scan is kill-path-only.

#[derive(Debug, Clone)]
struct ProcEntry {
    pid: i64,
    exe_realpath: String,
    cmdline: String,
    ppid: i64,
    pgrp: i64,
}

/// Parse ppid + pgrp from a /proc/<pid>/stat line. The comm field is
/// in parens and may contain spaces and parens: find the LAST ')',
/// split after it; tokens are then fields 3.. (state, ppid, pgrp,
/// ...), so ppid is tokens[1] and pgrp is tokens[2].
fn parse_stat_ppid_pgrp(stat: &str) -> Option<(i64, i64)> {
    let close = stat.rfind(')')?;
    let rest = stat.get(close + 1..)?;
    let tokens: Vec<&str> = rest.split_whitespace().collect();
    if tokens.len() < 3 {
        return None;
    }
    let ppid = tokens[1].parse::<i64>().ok()?;
    let pgrp = tokens[2].parse::<i64>().ok()?;
    Some((ppid, pgrp))
}

fn scan_proc(proc_root: &str) -> Vec<ProcEntry> {
    let Ok(rd) = fs::read_dir(proc_root) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in rd.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if !name.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        let Ok(pid) = name.parse::<i64>() else {
            continue;
        };
        let dir = format!("{proc_root}/{pid}");
        // Exe link unreadable (died mid-scan, permission) -> skip.
        let Ok(exe) = fs::read_link(format!("{dir}/exe")) else {
            continue;
        };
        let Ok(exe_realpath) = fs::canonicalize(&exe) else {
            continue;
        };
        let cmdline = fs::read(format!("{dir}/cmdline"))
            .map(|b| {
                b.iter()
                    .map(|&c| if c == 0 { b' ' } else { c })
                    .collect::<Vec<u8>>()
            })
            .map(|b| String::from_utf8_lossy(&b).into_owned())
            .unwrap_or_default();
        let (ppid, pgrp) = fs::read_to_string(format!("{dir}/stat"))
            .ok()
            .and_then(|s| parse_stat_ppid_pgrp(&s))
            .unwrap_or((-1, -1));
        out.push(ProcEntry {
            pid,
            exe_realpath: exe_realpath.to_string_lossy().into_owned(),
            cmdline,
            ppid,
            pgrp,
        });
    }
    out.sort_by_key(|p| p.pid);
    out
}

fn pid_alive(pid: i64) -> bool {
    // kill(pid, 0) probes existence without sending a signal.
    // ESRCH -> dead; EPERM -> alive but not ours (treat as alive).
    let r = unsafe { libc::kill(pid as i32, 0) };
    if r == 0 {
        return true;
    }
    std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

fn signal_pid(pid: i64, sig: i32) -> bool {
    unsafe { libc::kill(pid as i32, sig) == 0 }
}

fn signal_pgrp(pgid: i64, sig: i32) -> bool {
    unsafe { libc::kill(-(pgid as i32), sig) == 0 }
}

/// WO-CR-01: kill a timed-out child's whole process group. The
/// child is its own group leader by construction (u8 spawns with
/// process_group(0), pgid == child pid), so the WO-CR-02
/// pgid==pid guard is satisfied by construction here — unlike the
/// scheduler case, where the group is the launcher's. SIGKILL
/// directly (the direct child already got SIGKILL from u8; this
/// is the cleanup for the grandchildren it left behind — the
/// load-81 shape). Returns true when no /proc entry carries that
/// pgrp afterwards.
fn kill_timed_out_group(pgid: i64) -> bool {
    if pgid <= 0 {
        return false;
    }
    signal_pgrp(pgid, libc::SIGKILL);
    std::thread::sleep(Duration::from_millis(500));
    !scan_proc("/proc").iter().any(|p| p.pgrp == pgid)
}

/// The WO-CR-02 guard decision, pure and unit-tested: a group kill
/// is allowed ONLY when the target is its own group leader
/// (pgid == pid). Anything else (shared launcher group, unknown
/// pgrp) is pid-only — never kill(-pgid) into a group the target
/// does not own.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum KillTarget {
    Group(i64),
    PidOnly(i64),
}

fn decide_kill_target(pid: i64, pgrp: i64) -> KillTarget {
    if pgrp > 0 && pgrp == pid {
        KillTarget::Group(pgrp)
    } else {
        KillTarget::PidOnly(pid)
    }
}

fn term_then_kill(target: KillTarget) -> bool {
    // SIGTERM, grace, SIGKILL if still alive. Returns true when the
    // pid (or, for a group kill, the leader pid) is gone afterwards.
    let pid = match target {
        KillTarget::Group(g) => g,
        KillTarget::PidOnly(p) => p,
    };
    match target {
        KillTarget::Group(g) => {
            signal_pgrp(g, libc::SIGTERM);
        }
        KillTarget::PidOnly(p) => {
            signal_pid(p, libc::SIGTERM);
        }
    }
    let deadline = unix_now() + KILL_GRACE_SECS as i64;
    while unix_now() < deadline {
        if !pid_alive(pid) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(500));
    }
    match target {
        KillTarget::Group(g) => {
            signal_pgrp(g, libc::SIGKILL);
        }
        KillTarget::PidOnly(p) => {
            signal_pid(p, libc::SIGKILL);
        }
    }
    std::thread::sleep(Duration::from_millis(500));
    !pid_alive(pid)
}

struct KillOutcome {
    scheduler_pid: i64,
    scheduler_target: KillTarget,
    scheduler_gone: bool,
    workers_killed: Vec<i64>,
    workers_persisting: Vec<i64>,
    notes: Vec<String>,
}

/// WO-CR-02 safe scheduler kill. ONLY for a diagnosed-stuck
/// scheduler (SPEC §5.3), called by the repair path and by nothing
/// else. Procedure (research §6 / WO-CR-02 row):
///  1. Enumerate live workers for the job FIRST (while the
///     scheduler lives, so ppid attribution works): exe-link ==
///     factory-worker AND (cmdline carries `--workdir <jobdir>`
///     OR ppid == scheduler pid).
///  2. Kill the scheduler: group kill ONLY if pgid == pid, else
///     pid-only (+ alert: shared launcher group).
///  3. Kill each worker's group (same pgid == pid guard per worker).
///  4. Bounded-wait 60s for workers to exit. Persisting workers ->
///     alert, NO relaunch (the caller must not relaunch into a
///     collision; session-separated test commands are covered by
///     their own 1200s/600s timeouts as the backstop).
fn kill_scheduler_guarded(
    cfg: &Config,
    job_dir: &str,
    scheduler_pid: i64,
    diagnosis: &str,
) -> KillOutcome {
    let mut notes = vec![format!("diagnosis: {diagnosis}")];
    let procs = scan_proc("/proc");
    let worker_bin = fs::canonicalize(&cfg.worker_binary)
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|_| cfg.worker_binary.clone());
    let workdir_flag = format!("--workdir {job_dir}");
    let mut workers: Vec<ProcEntry> = procs
        .iter()
        .filter(|p| {
            p.exe_realpath == worker_bin
                && (p.cmdline.contains(&workdir_flag) || p.ppid == scheduler_pid)
        })
        .cloned()
        .collect();
    workers.sort_by_key(|p| p.pid);
    notes.push(format!(
        "workers enumerated for job: {:?}",
        workers.iter().map(|w| w.pid).collect::<Vec<_>>()
    ));

    // Scheduler kill: guard first.
    let sched_pgrp = procs
        .iter()
        .find(|p| p.pid == scheduler_pid)
        .map(|p| p.pgrp)
        .unwrap_or(-1);
    let target = decide_kill_target(scheduler_pid, sched_pgrp);
    match target {
        KillTarget::Group(g) => notes.push(format!(
            "scheduler {scheduler_pid} is group leader (pgid {g} == pid): group kill"
        )),
        KillTarget::PidOnly(_) => notes.push(format!(
            "scheduler {scheduler_pid} shares its launcher group (pgid {sched_pgrp} != pid): pid-only kill, launcher group untouched (F-1)"
        )),
    }
    let scheduler_gone = term_then_kill(target);
    if !scheduler_gone {
        notes.push(format!("scheduler {scheduler_pid} STILL ALIVE after SIGKILL"));
    }

    // Worker kills: same guard per worker (workers run in their own
    // pgroups via process_group(0), so pgid == pid is expected —
    // verified, never assumed).
    let mut workers_killed = Vec::new();
    let mut workers_persisting = Vec::new();
    for w in &workers {
        let wt = decide_kill_target(w.pid, w.pgrp);
        if term_then_kill(wt) {
            workers_killed.push(w.pid);
        } else {
            workers_persisting.push(w.pid);
            notes.push(format!("worker {} STILL ALIVE after SIGKILL", w.pid));
        }
    }

    // Bounded wait for the killed workers to actually exit.
    let deadline = unix_now() + WORKER_EXIT_WAIT_SECS as i64;
    let mut pending: Vec<i64> = workers_killed.clone();
    while !pending.is_empty() && unix_now() < deadline {
        pending.retain(|p| pid_alive(*p));
        if !pending.is_empty() {
            std::thread::sleep(Duration::from_secs(2));
        }
    }
    for p in pending {
        workers_persisting.push(p);
        workers_killed.retain(|k| *k != p);
        notes.push(format!("worker {p} persisting after {WORKER_EXIT_WAIT_SECS}s wait"));
    }
    if !workers_persisting.is_empty() {
        notes.push("workers persisting: NO RELAUNCH (would collide)".to_string());
    }

    KillOutcome {
        scheduler_pid,
        scheduler_target: target,
        scheduler_gone,
        workers_killed,
        workers_persisting,
        notes,
    }
}

// --- D6 receipt verification (SPEC §4.2) ----------------------------
//
// Tier 1 (primary gate, always): deterministic direct-test re-run
// in the unit worktree, counts compared to the receipt's claim.
// Tier 2 (adv-verifier, adapted envelope only): shape-only rejects
// (COMMIT_UNATTESTED / TEST_UNATTESTED) are NON-substantive — Tier
// 1's verdict stands. Substantive rejects (SIGNATURE_INVALID,
// TEST_EXIT_MISMATCH, EVIDENCE_MISSING, ...) mean re-dispatch.
// Exit 2 from the verifier = tooling error, UNKNOWN.

struct VerifyOutcome {
    tier1_pass: bool,
    tier1_detail: String,
    tier2_verdict: String,
    tier2_substantive: bool,
    tier2_detail: String,
}

fn verify_receipt(
    cfg: &Config,
    key: Option<&[u8]>,
    job: &str,
    unit: &str,
) -> Result<VerifyOutcome, String> {
    let job_dir = format!("{}/{}", cfg.jobs_dir, job);
    let receipt_path = format!("{job_dir}/receipts/units/{unit}.receipt.json");
    let receipt_text = fs::read_to_string(&receipt_path)
        .map_err(|e| format!("receipt unreadable: {e}"))?;
    let view = u2::parse_receipt(&receipt_text).map_err(|e| e.to_string())?;
    let worktree = format!("{}/worktrees/{}-{unit}", cfg.factory_root, job);
    if !std::path::Path::new(&worktree).is_dir() {
        return Err(format!("worktree missing: {worktree}"));
    }

    // Tier 1: direct cargo test re-run (factory skill verify rule).
    // Skip honestly when RAM is tight (SPEC §10: available < 1GB).
    let tier1 = run_tier1(cfg, job, &worktree, &view)?;
    let tier1_pass = tier1.0;
    let tier1_detail = tier1.1;

    // Tier 2: adv-verifier on the adapted done.json-shaped envelope.
    let mut tier2_verdict = "SKIPPED".to_string();
    let mut tier2_substantive = false;
    let mut tier2_detail = "no key: cannot seal the adapted envelope".to_string();
    if let Some(k) = key {
        match run_tier2(cfg, k, job, unit, &job_dir, &worktree, &receipt_path, &view) {
            Ok((v, s, d)) => {
                tier2_verdict = v;
                tier2_substantive = s;
                tier2_detail = d;
            }
            Err(e) => {
                tier2_verdict = "ERROR".to_string();
                tier2_detail = e;
            }
        }
    }

    Ok(VerifyOutcome {
        tier1_pass,
        tier1_detail,
        tier2_verdict,
        tier2_substantive,
        tier2_detail,
    })
}

fn available_ram_mb() -> Option<u64> {
    let text = fs::read_to_string("/proc/meminfo").ok()?;
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("MemAvailable:") {
            let num: String = rest.trim().trim_end_matches("kB").trim().to_string();
            return num.parse::<u64>().ok().map(|kb| kb / 1024);
        }
    }
    None
}

fn run_tier1(
    cfg: &Config,
    job: &str,
    worktree: &str,
    view: &u2::ReceiptView,
) -> Result<(bool, String), String> {
    if let Some(mb) = available_ram_mb() {
        if mb < 1024 {
            return Ok((
                false,
                format!("TIER-1-SKIPPED: available RAM {mb}MB < 1024MB (SPEC §10)"),
            ));
        }
    }
    // Per-job target dir, exactly as the worker sets it (RISK-16:
    // never share a target dir across jobs).
    let target_dir = format!("{}/shared-target/{job}", cfg.factory_root);
    let argv = vec!["cargo".to_string(), "test".to_string()];
    let env = vec![("CARGO_TARGET_DIR".to_string(), target_dir)];
    let res = run_guarded(&argv, worktree, 600, &env)?;
    // The re-run must agree with the receipt: exit 0 iff test_pass.
    let rerun_pass = !res.timed_out && res.exit_code == 0;
    let agree = rerun_pass == view.test_pass;
    let tail: Vec<&str> = res
        .stdout_tail
        .iter()
        .chain(res.stderr_tail.iter())
        .map(|s| s.as_str())
        .collect();
    // The FIRST "test result:" line is the lib-test summary; the
    // last one is the doc-tests line ("0 passed") — taking the
    // last made every D6 detail read "0 passed" for units with
    // 10–27 passing tests.
    let result_line = tail
        .iter()
        .find(|l| l.contains("test result:"))
        .map(|s| s.to_string())
        // No "test result:" line means cargo failed before running
        // tests (bad manifest, missing toolchain, proxy dispatch):
        // surface the last stderr line instead of an empty detail
        // (the D6 re-verification failed blind on this, 2026-11-20).
        .unwrap_or_else(|| {
            res.stderr_tail
                .iter()
                .rev()
                .find(|l| !l.trim().is_empty())
                .map(|s| format!("stderr: {s}"))
                .unwrap_or_default()
        });
    Ok((
        agree,
        format!(
            "receipt test_pass={} rerun exit={} timed_out={} agree={} :: {result_line}",
            view.test_pass, res.exit_code, res.timed_out, agree
        ),
    ))
}

fn run_tier2(
    cfg: &Config,
    key: &[u8],
    job: &str,
    unit: &str,
    job_dir: &str,
    worktree: &str,
    receipt_path: &str,
    view: &u2::ReceiptView,
) -> Result<(String, bool, String), String> {
    // Adapted envelope: done.json-shaped R1 envelope (SPEC §4.2).
    let status = if view.test_pass { "done" } else { "failed" };
    // The EXACT re-run command (SPEC §4.2): adv-verifier runs it via
    // `sh -c` with cwd=--repo, so it must be shell-runnable from any
    // cwd and reproduce the Tier-1 run (same manifest, same target
    // dir). "cargo test (cwd ...)" is NOT shell syntax — sh exits 2
    // and the re-run fails as a spurious substantive
    // TEST_EXIT_MISMATCH on a good unit. Fixed 2026-11-20 (resume
    // lane, verified against adv-verifier/src/main.rs run_with_timeout).
    let test_command = format!(
        "CARGO_TARGET_DIR={}/shared-target/{job} cargo test --manifest-path {worktree}/Cargo.toml",
        cfg.factory_root
    );
    let claimed_exit = if view.test_pass { 0 } else { 1 };
    let commit = git_head(worktree).unwrap_or_default();
    let payload = serde_json::json!({
        "wave": job,
        "lane": unit,
        "status": status,
        "test_command": test_command,
        "claimed_exit": claimed_exit,
        "evidence_paths": [receipt_path, format!("{worktree}/src/{unit}.rs")],
        "commit": commit,
    });
    let claim_id = u6::canonical_id(&payload).map_err(|e| e.to_string())?;
    let env = u6::wrap(ACTOR, &claim_id, "claimed", &payload, "GENESIS", &rfc3339_now(), key)
        .map_err(|e| e.to_string())?;
    // Named <lane>.done.json: adv-verifier derives the lane from the
    // receipt filename (strip_suffix ".done.json", main.rs:247); any
    // other name is a guaranteed spurious BINDING_MISMATCH. Fixed
    // 2026-11-20 (resume lane).
    let env_path = format!("{}/{unit}.done.json", cfg.state_dir);
    atomic_write_file(&env_path, &serde_json::to_string(&env).map_err(|e| e.to_string())?)?;

    let worker_id = format!("{job}-{unit}");
    let argv = u8::verifier_argv(
        &cfg.verifier_binary,
        job_dir,
        &env_path,
        &cfg.factory_root,
        &worker_id,
        120,
    );
    let res = run_guarded(&argv, &cfg.state_dir, 150, &[])?;
    let _ = fs::remove_file(&env_path);
    if res.timed_out {
        return Ok((
            "TIMEOUT".to_string(),
            false,
            "adv-verifier timed out (UNKNOWN, Tier 1 stands)".to_string(),
        ));
    }
    if res.exit_code == 2 {
        return Ok((
            "TOOLING-ERROR".to_string(),
            false,
            "adv-verifier exit 2 (usage/tooling error, UNKNOWN, Tier 1 stands)".to_string(),
        ));
    }
    // Verdict JSON is pretty-printed multi-line stdout with `verdict`
    // LAST: parse the whole tail as ONE document. A line-by-line
    // parse never matches (no single line is valid JSON), which made
    // every reject report REJECT(UNKNOWN) with empty reasons — and
    // empty reasons classify as non-substantive, hiding real
    // rejects. Fixed 2026-11-20 (resume lane). If the tail is
    // truncated (stdout_tail keeps the last 40 lines), fall back to
    // substring scans for the verdict + known reason codes.
    let mut verdict = "UNKNOWN".to_string();
    let mut reasons: Vec<String> = Vec::new();
    let joined = res.stdout_tail.join("\n");
    if let Ok(v) = serde_json::from_str::<serde_json::Value>(&joined) {
        if let Some(s) = v.get("verdict").and_then(|x| x.as_str()) {
            verdict = s.to_string();
        }
        if let Some(arr) = v.get("reasons").and_then(|x| x.as_array()) {
            reasons = arr
                .iter()
                .filter_map(|x| x.as_str().map(|s| s.to_string()))
                .collect();
        }
    } else {
        for line in res.stdout_tail.iter().rev() {
            if let Some(rest) = line.trim().strip_prefix("\"verdict\":") {
                verdict = rest
                    .trim()
                    .trim_matches(|c| c == '"' || c == ',')
                    .to_string();
                break;
            }
        }
        const CODES: [&str; 9] = [
            "SIGNATURE_INVALID",
            "TEST_EXIT_MISMATCH",
            "EVIDENCE_MISSING",
            "SELF_SIGNED",
            "COMMIT_NOT_FOUND",
            "CLAIM_BOUNDARY_UNKNOWN",
            "COMMIT_UNATTESTED",
            "TEST_UNATTESTED",
            "BINDING_MISMATCH",
        ];
        for c in CODES {
            if joined.contains(c) {
                match res.stdout_tail.iter().find(|l| l.contains(c)) {
                    Some(l) => reasons.push(
                        l.trim()
                            .trim_matches(|ch| ch == '"' || ch == ',')
                            .to_string(),
                    ),
                    None => reasons.push(c.to_string()),
                }
            }
        }
    }
    if res.exit_code == 0 {
        return Ok(("ACCEPT".to_string(), false, format!("verdict {verdict}")));
    }
    let substantive = u2::verifier_reject_is_substantive(&reasons);
    Ok((
        format!("REJECT({verdict})"),
        substantive,
        format!("reasons: {}", reasons.join("; ")),
    ))
}

fn git_head(worktree: &str) -> Option<String> {
    let argv = vec![
        "git".to_string(),
        "-C".to_string(),
        worktree.to_string(),
        "rev-parse".to_string(),
        "HEAD".to_string(),
    ];
    let res = run_guarded(&argv, worktree, 30, &[]).ok()?;
    if res.exit_code != 0 || res.stdout_tail.is_empty() {
        return None;
    }
    Some(res.stdout_tail[0].trim().to_string())
}

// --- scan + plan + execute -------------------------------------------

struct Ctx<'a> {
    cfg: &'a Config,
    key: Option<Vec<u8>>,
    armed: bool,
    counters: Counters,
    counters_dirty: bool,
}

struct JobOutcome {
    job: String,
    findings: Vec<String>,
    alerts: Vec<String>,
    actions_taken: Vec<String>,
    needs_attention: bool,
}

fn probe_verdict_str(v: u4::ProbeVerdict) -> &'static str {
    match v {
        u4::ProbeVerdict::Green => "green",
        u4::ProbeVerdict::RedEperm => "red_eperm",
        u4::ProbeVerdict::RedEdquot => "red_edquot",
        u4::ProbeVerdict::RedEnospc => "red_enospc",
        u4::ProbeVerdict::RedReadback => "red_readback",
        u4::ProbeVerdict::RedOther => "red_other",
    }
}

fn class_snake(c: u2::FailureClass) -> &'static str {
    match c {
        u2::FailureClass::Timeout => "timeout",
        u2::FailureClass::EnvironmentIo => "environment_io",
        u2::FailureClass::GenerateFail => "generate_fail",
        u2::FailureClass::TypednessFail => "typedness_fail",
        u2::FailureClass::ScopeReject => "scope_reject",
        u2::FailureClass::CrateSetupFail => "crate_setup_fail",
        u2::FailureClass::TestFail => "test_fail",
        u2::FailureClass::CollectFail => "collect_fail",
        u2::FailureClass::Unknown => "unknown",
    }
}

fn job_dir_of(cfg: &Config, job: &str) -> String {
    format!("{}/{}", cfg.jobs_dir, job)
}

// --- §3 cross-invocation ledgers (WO-CR-04 / F-3) -------------------
// The CLI is single-shot, so D3's "before" snapshot, D6's "receipt
// appeared since the last scan", and FM-5's "target size changed
// since the last scan" must come from files the CLI maintains each
// scan. All three are atomic writes (u7 discipline).

fn proc_snapshot_path(state_dir: &str) -> String {
    format!("{state_dir}/proc-snapshot.json")
}

fn receipt_hashes_path(state_dir: &str) -> String {
    format!("{state_dir}/receipt-hashes.json")
}

fn target_sizes_path(state_dir: &str) -> String {
    format!("{state_dir}/target-sizes.json")
}

fn load_proc_snapshot(state_dir: &str) -> Vec<u3::ProcInfo> {
    fs::read_to_string(proc_snapshot_path(state_dir))
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_default()
}

fn save_proc_snapshot(state_dir: &str, procs: &[u3::ProcInfo]) {
    if let Ok(text) = serde_json::to_string(procs) {
        let _ = atomic_write_file(&proc_snapshot_path(state_dir), &text);
    }
}

/// job -> unit -> sha256 hex of the receipt file bytes.
type ReceiptHashes = HashMap<String, HashMap<String, String>>;

fn load_receipt_hashes(state_dir: &str) -> ReceiptHashes {
    fs::read_to_string(receipt_hashes_path(state_dir))
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_default()
}

fn save_receipt_hashes(state_dir: &str, hashes: &ReceiptHashes) {
    if let Ok(text) = serde_json::to_string(hashes) {
        let _ = atomic_write_file(&receipt_hashes_path(state_dir), &text);
    }
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct TargetSize {
    bytes: u64,
    ts: i64,
}

/// job -> target-dir path -> size at last sweep.
type TargetSizes = HashMap<String, HashMap<String, TargetSize>>;

fn load_target_sizes(state_dir: &str) -> TargetSizes {
    fs::read_to_string(target_sizes_path(state_dir))
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_default()
}

fn save_target_sizes(state_dir: &str, sizes: &TargetSizes) {
    if let Ok(text) = serde_json::to_string(sizes) {
        let _ = atomic_write_file(&target_sizes_path(state_dir), &text);
    }
}

/// WO-CR-05: attribute a scheduler pid to a job. IDENTITY is the
/// exe link (never cmdline — the pgrep lesson); ATTRIBUTION is
/// the cmdline --workdir flag. Returns the lowest matching pid
/// (several matching is a duplicate launch — D8 territory — and
/// the caller reports the count separately).
fn attribute_scheduler(
    procs: &[ProcEntry],
    scheduler_binary: &str,
    job_dir: &str,
) -> Option<i64> {
    let canon = fs::canonicalize(scheduler_binary)
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|_| scheduler_binary.to_string());
    let flag = format!("--workdir {job_dir}");
    let flag_eq = format!("--workdir={job_dir}");
    procs
        .iter()
        .filter(|p| {
            p.exe_realpath == canon
                && (p.cmdline.contains(&flag) || p.cmdline.contains(&flag_eq))
        })
        .map(|p| p.pid)
        .min()
}

enum JobScheduler {
    Alive(i64),
    Dead,
    Unknown,
}

/// Per-job scheduler state, re-checked at execution time:
/// Alive(pid) when a scheduler is attributed to this job, Dead
/// when NO scheduler runs estate-wide, Unknown when schedulers
/// run but none is attributable to this job (fail-closed — an
/// unattributed scheduler may be this job's).
fn job_scheduler_state(cfg: &Config, job_dir: &str) -> JobScheduler {
    let procs = scan_proc("/proc");
    if let Some(pid) = attribute_scheduler(&procs, &cfg.scheduler_binary, job_dir) {
        return JobScheduler::Alive(pid);
    }
    match u3::liveness("/proc", &cfg.scheduler_binary, &cfg.worker_binary) {
        Ok(l) if l.scheduler_count == 0 => JobScheduler::Dead,
        _ => JobScheduler::Unknown,
    }
}

/// D2 quiescence grace (WO-CR-10): drop running_with_receipt
/// drifts whose receipt is younger than QUIESCENCE_SECS — the
/// normal completion transient, not drift. Returns
/// (kept_drifts, suppressed_descriptions) so the suppression is
/// recorded, not hidden.
fn apply_quiescence(snap: &u1::JobSnapshot, now: i64) -> (Vec<u1::Drift>, Vec<String>) {
    let mut kept = Vec::new();
    let mut suppressed = Vec::new();
    for d in &snap.drifts {
        if d.kind == "running_with_receipt" {
            let age = snap
                .units
                .iter()
                .find(|u| u.id == d.unit_id)
                .and_then(|u| u.receipt.mtime_unix)
                .map(|m| now - m);
            if let Some(a) = age {
                if a < QUIESCENCE_SECS {
                    suppressed.push(format!(
                        "drift {} running_with_receipt suppressed (receipt {}s old, quiescence grace)",
                        d.unit_id, a
                    ));
                    continue;
                }
            }
        }
        kept.push(d.clone());
    }
    (kept, suppressed)
}

/// FreeTargets selection (WO-CR-10, SPEC §5.4): candidates
/// (path, bytes, live) sorted LARGEST-FIRST, live dirs skipped,
/// cumulative bytes capped at `cap`. A candidate that would
/// exceed the cap is skipped (a smaller one may still fit).
/// Returns the selected (path, bytes) list in deletion order.
fn select_free_targets(cands: &[(String, u64, bool)], cap: u64) -> Vec<(String, u64)> {
    let mut sorted: Vec<(String, u64)> = cands
        .iter()
        .filter(|(_, _, live)| !live)
        .map(|(p, b, _)| (p.clone(), *b))
        .collect();
    sorted.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
    let mut out = Vec::new();
    let mut total: u64 = 0;
    for (p, b) in sorted {
        if total + b > cap {
            continue;
        }
        total += b;
        out.push((p, b));
    }
    out
}

/// One job, end to end: snapshot -> classify -> liveness -> probe ->
/// plan -> (repair+armed only) execute -> seal -> ledger -> outbox.
/// Fail-closed (§5.8): any unclassifiable state becomes an alert and
/// NOTHING else happens to that job.
fn scan_job(ctx: &mut Ctx, job: &str, execute: bool) -> JobOutcome {
    let cfg = ctx.cfg;
    let job_dir = job_dir_of(cfg, job);
    let mut out = JobOutcome {
        job: job.to_string(),
        findings: Vec::new(),
        alerts: Vec::new(),
        actions_taken: Vec::new(),
        needs_attention: false,
    };
    let now = unix_now();
    let mode = if ctx.armed { "armed" } else { "dry-run" };

    // u1 snapshot.
    let snap = match u1::snapshot(&job_dir) {
        Ok(s) => s,
        Err(e) => {
            out.alerts.push(format!("UNKNOWN snapshot {job}: {e}"));
            out.needs_attention = true;
            return out;
        }
    };
    // §3 ledgers (WO-CR-04), maintained on EVERY scan — including
    // for done jobs, so the ledgers stay current.
    let jc = ctx.counters.jobs.get(job).cloned().unwrap_or_default();
    let mut hashes = load_receipt_hashes(&cfg.state_dir);
    let job_hashes = hashes.entry(job.to_string()).or_default();
    let mut new_receipts: Vec<String> = Vec::new();
    for u in &snap.units {
        if !u.receipt.exists {
            continue;
        }
        let rp = u.receipt_path.clone().unwrap_or_else(|| {
            format!("{job_dir}/receipts/units/{}.receipt.json", u.id)
        });
        if let Ok(bytes) = fs::read(&rp) {
            let h = u6::sha256_hex(&bytes);
            if job_hashes.get(&u.id) != Some(&h) {
                new_receipts.push(u.id.clone());
            }
            job_hashes.insert(u.id.clone(), h);
        }
    }
    new_receipts.sort();
    save_receipt_hashes(&cfg.state_dir, &hashes);

    // FM-5 target-size ledger + wipe detection.
    let mut sizes = load_target_sizes(&cfg.state_dir);
    let job_sizes = sizes.entry(job.to_string()).or_default();
    for cand in [
        format!("{}/shared-target/{job}", cfg.factory_root),
        format!("{job_dir}/assembly/target"),
    ] {
        if !std::path::Path::new(&cand).exists() {
            continue;
        }
        let bytes = dir_size(&cand);
        if let Some(prev) = job_sizes.get(&cand) {
            if prev.bytes > 0
                && bytes * WIPE_DROP_DEN < prev.bytes * WIPE_DROP_NUM
                && !jc
                    .repairs
                    .iter()
                    .any(|m| m.kind == "free-targets" && m.ts > prev.ts)
            {
                let msg = format!(
                    "FM-5 wipe suspected: {cand} shrank {} -> {} bytes since the last sweep with no remediator free-action on record",
                    prev.bytes, bytes
                );
                out.findings.push(msg.clone());
                if !snap.all_done {
                    out.alerts.push(msg);
                    out.needs_attention = true;
                }
            }
        }
        job_sizes.insert(cand, TargetSize { bytes, ts: now });
    }
    save_target_sizes(&cfg.state_dir, &sizes);

    // D2 quiescence grace (WO-CR-10): the completion transient is
    // not drift.
    let (kept_drifts, suppressed) = apply_quiescence(&snap, now);
    for s in suppressed {
        out.findings.push(s);
    }
    if !kept_drifts.is_empty() {
        for d in &kept_drifts {
            out.findings
                .push(format!("drift {}: {} ({})", d.unit_id, d.kind, d.detail));
        }
        out.needs_attention = true;
    }
    if snap.all_done {
        // Success decay (WO-CR-09, k8s-style): a completed job is
        // forgiven — its repair counters reset, closing the
        // breaker (including after a half-open probe).
        if ctx.counters.jobs.remove(job).is_some() {
            ctx.counters_dirty = true;
            out.findings.push(
                "job all done — repair counters reset (success decay)".to_string(),
            );
        } else {
            out.findings.push("job all done".to_string());
        }
        return out;
    }

    // u3 liveness (estate-wide count — the 3-scheduler cap) +
    // WO-CR-05 per-job attribution (exe-link identity + cmdline
    // --workdir). An error here is UNKNOWN (fail-closed): without
    // liveness the planner cannot tell dead from alive, so no plan
    // is built and no repair is attempted for this job.
    let live = match u3::liveness("/proc", &cfg.scheduler_binary, &cfg.worker_binary) {
        Ok(l) => l,
        Err(e) => {
            out.alerts.push(format!("UNKNOWN liveness {job}: {e}"));
            out.needs_attention = true;
            alert_out(ctx, job, &format!("liveness unknown: {e}"));
            return out;
        }
    };
    let scheduler_count = live.scheduler_count as i64;
    let procs = scan_proc("/proc");
    let scheduler_pid = attribute_scheduler(&procs, &cfg.scheduler_binary, &job_dir);
    let scheduler_alive = scheduler_pid.is_some();
    if live.scheduler_count > 0 && scheduler_pid.is_none() {
        // Schedulers run, but none is attributable to this job —
        // one of them may be this job's (launched without
        // --workdir). Fail-closed: no plan, no repair.
        out.alerts.push(format!(
            "UNKNOWN liveness {job}: {} scheduler(s) estate-wide, none attributable to this job (WO-CR-05)",
            live.scheduler_count
        ));
        out.needs_attention = true;
        alert_out(
            ctx,
            job,
            "schedulers running but none attributable to this job",
        );
        return out;
    }
    if live.scheduler_count > 1 {
        out.findings.push(format!(
            "note: {} schedulers estate-wide; this job's scheduler pid: {:?}",
            live.scheduler_count, scheduler_pid
        ));
    }

    // D3 CPU delta against the persisted prior proc snapshot
    // (WO-CR-04). First scan has no prior snapshot -> None (D3
    // needs two scans; correct, not a gap).
    let prior_snapshot = load_proc_snapshot(&cfg.state_dir);
    let current_procs = match u3::list_processes("/proc") {
        Ok(p) => p,
        Err(e) => {
            out.alerts.push(format!("UNKNOWN proc list {job}: {e}"));
            out.needs_attention = true;
            alert_out(ctx, job, &format!("proc list unknown: {e}"));
            return out;
        }
    };
    let scheduler_cpu_delta =
        scheduler_pid.and_then(|pid| u3::cpu_delta(&prior_snapshot, &current_procs, pid));
    save_proc_snapshot(&cfg.state_dir, &current_procs);

    // u2 classification of failed units.
    let mut failed_units: Vec<String> = Vec::new();
    let mut failed_classes: Vec<String> = Vec::new();
    // D-4: parallel evidence channel — the recorded verifier
    // reject for each failed unit, verbatim, or Null when none.
    let mut failed_evidence: Vec<serde_json::Value> = Vec::new();
    for u in &snap.units {
        if u.status != u1::UnitStatus::Failed {
            continue;
        }
        failed_units.push(u.id.clone());
        let receipt_path = u.receipt_path.clone().unwrap_or_else(|| {
            format!("{job_dir}/receipts/units/{}.receipt.json", u.id)
        });
        // D-4: a failed unit with a recorded substantive verify
        // reject whose receipt sha still matches is class
        // `verify_reject` — NOT test_fail (a SIGNATURE_INVALID
        // reject is not a test failure). A superseded receipt
        // (sha mismatch) falls through to u2 classification.
        let mut evidence = serde_json::Value::Null;
        let mut class_override: Option<String> = None;
        // D-5: liveness is the single `live_verify_reject`
        // definition (record + receipt sha match); the record
        // itself is fetched only for the verbatim evidence.
        if live_verify_reject(&jc, &u.id, &receipt_path) {
            if let Some(rec) = jc.verify_rejects.get(&u.id) {
                class_override = Some("verify_reject".to_string());
                evidence = serde_json::json!({
                    "receipt_sha": rec.receipt_sha,
                    "reasons": rec.reasons,
                    "ts": rec.ts,
                });
            }
        }
        let class = match class_override {
            Some(c) => c,
            None => match fs::read_to_string(&receipt_path)
                .map_err(|e| e.to_string())
                .and_then(|t| u2::parse_receipt(&t).map_err(|e| e.to_string()))
            {
                Ok(view) => class_snake(u2::classify(&view).class).to_string(),
                Err(e) => {
                    out.alerts.push(format!(
                        "UNKNOWN receipt {} ({}): {e}",
                        u.id, receipt_path
                    ));
                    out.needs_attention = true;
                    "unknown".to_string()
                }
            },
        };
        failed_classes.push(class);
        failed_evidence.push(evidence);
    }

    // u4 overlay probes: job dir AND the job's shared target dir.
    let target_dir = format!("{}/shared-target/{job}", cfg.factory_root);
    let probe_job = u4::probe(&job_dir).map(|r| r.verdict);
    let probe_target = u4::probe(&target_dir).map(|r| r.verdict);
    let mut probe_verdict = "green";
    for p in [&probe_job, &probe_target] {
        match p {
            Ok(v) => {
                let s = probe_verdict_str(*v);
                if s != "green" {
                    probe_verdict = s;
                }
            }
            Err(e) => {
                out.alerts.push(format!("UNKNOWN probe {job}: {e}"));
                out.needs_attention = true;
            }
        }
    }
    if probe_verdict != "green" {
        out.findings
            .push(format!("overlay probe {probe_verdict}"));
        out.needs_attention = true;
    }

    // Planner input (u5). scheduler_cpu_delta comes from the
    // persisted prior proc snapshot (WO-CR-04) — the D3 stuck
    // rule can now fire, and the WO-CR-02 kill path has a trigger.
    let state_age = now - snap.state_mtime_unix;
    let receipt_age = snap
        .units
        .iter()
        .filter_map(|u| u.receipt.mtime_unix)
        .max()
        .map(|m| now - m)
        .unwrap_or(state_age);
    let is_startup_death = startup_death(&jc, now, scheduler_alive);
    let input = u5::PlannerInput {
        job: job.to_string(),
        mode: mode.to_string(),
        scheduler_alive,
        scheduler_cpu_delta,
        state_mtime_age_secs: state_age,
        receipt_mtime_age_secs: receipt_age,
        drift_kinds: kept_drifts.iter().map(|d| d.kind.clone()).collect(),
        failed_units: failed_units.clone(),
        failed_classes: failed_classes.clone(),
        failed_evidence: failed_evidence.clone(),
        probe_verdict: probe_verdict.to_string(),
        scheduler_kills_24h: count_kills_24h(&jc.kills, now),
        repairs_24h: count_24h(&jc.repairs, now),
        redispatches_for_unit: jc.redispatches.clone(),
        stuck_secs: cfg.stuck_secs,
        has_non_terminal: snap.has_pending || snap.has_running || snap.any_failed,
        scheduler_count,
        last_repair_ts: last_repair_ts(&jc),
        now_unix: now,
        orphan_tmp_files: snap.orphan_tmp_files.clone(),
        startup_death: is_startup_death,
        startup_deaths_24h: count_startup_deaths_24h(&jc, now),
        new_receipts: new_receipts.clone(),
    };
    let plan = match u5::plan(&input) {
        Ok(p) => p,
        Err(e) => {
            out.alerts.push(format!("UNKNOWN planner {job}: {e}"));
            out.needs_attention = true;
            return out;
        }
    };
    if plan.actions.is_empty() {
        out.findings.push("healthy or progressing: no actions".to_string());
        return out;
    }
    out.needs_attention = true;
    if plan.half_open_probe {
        out.findings.push(
            "half-open probe repair: budget exhausted, one probe admitted after the 6h cooldown"
                .to_string(),
        );
    }
    for a in &plan.actions {
        out.findings.push(format!(
            "plan {:?} {}: {}",
            a.kind,
            a.unit.clone().unwrap_or_default(),
            a.reason
        ));
    }
    for a in &plan.alerts {
        out.alerts.push(a.clone());
    }

    // Seal the plan (claimed in dry-run; claimed pre-execution when
    // armed — each executed action seals its own established receipt).
    let payload = serde_json::json!({
        "job": job,
        "mode": mode,
        "actions": plan.actions,
        "alerts": plan.alerts,
        "executable": plan.executable,
        "half_open_probe": plan.half_open_probe,
        "probe_verdict": probe_verdict,
        "scheduler_alive": scheduler_alive,
        "scheduler_count": scheduler_count,
    });
    seal_and_ledger(ctx, job, "claimed", payload, "repair plan");

    // Execution: repair command + armed + planner says executable.
    // check/sweep never execute (execute=false). A plan whose only
    // action is AlertParent is never executable (u5 rule).
    if execute && ctx.armed && plan.executable {
        let mut target_override: Option<String> = None;
        // WO-CR-10 re-probe loop: after FreeTargets turns the
        // probe green, the remaining overlay steps
        // (SwitchTargetDir, WaitGreenWindow) are skipped — the
        // list is never executed blindly.
        let mut overlay_green = false;
        for action in &plan.actions {
            if overlay_green
                && matches!(
                    action.kind,
                    u5::ActionKind::SwitchTargetDir | u5::ActionKind::WaitGreenWindow
                )
            {
                out.actions_taken.push(format!(
                    "skipped {:?}: probe green after free-targets",
                    action.kind
                ));
                continue;
            }
            match execute_action(
                ctx,
                job,
                &job_dir,
                action,
                &mut target_override,
                &snap,
                is_startup_death,
            ) {
                Ok(done) => {
                    out.actions_taken.push(done);
                    ctx.counters_dirty = true;
                    if action.kind == u5::ActionKind::FreeTargets {
                        let target_dir =
                            format!("{}/shared-target/{job}", cfg.factory_root);
                        let green_now = [u4::probe(&job_dir), u4::probe(&target_dir)]
                            .iter()
                            .all(|r| {
                                matches!(r, Ok(pr) if pr.verdict == u4::ProbeVerdict::Green)
                            });
                        if green_now {
                            overlay_green = true;
                            out.actions_taken.push(
                                "re-probe after free-targets: green, skipping switch/wait"
                                    .to_string(),
                            );
                        }
                    }
                }
                Err(e) => {
                    out.alerts.push(format!("action {:?} failed: {e}", action.kind));
                    // A failed repair counts against the bound and
                    // is NOT retried in this sweep (SPEC §5).
                    break;
                }
            }
        }
    } else if execute && !ctx.armed {
        out.findings
            .push("dry-run: plan reported, nothing executed".to_string());
    }

    // Drift outbox event (always, both modes; kept drifts only —
    // quiescence-suppressed transients are not drift).
    if !kept_drifts.is_empty() {
        let _ = outbox_append(
            cfg,
            "factory.drift",
            2,
            &format!("job {job}: {} drift(s)", kept_drifts.len()),
        );
    }
    out
}

fn seal_and_ledger(
    ctx: &mut Ctx,
    job: &str,
    status: &str,
    payload: serde_json::Value,
    what: &str,
) {
    let cfg = ctx.cfg;
    // WO-CR-08 chain-head checkpoint: the ledger entry carries the
    // latest receipt-chain seal, so a silent tail truncation is
    // detectable (forging the chain would require rewriting the
    // ledger too).
    let mut chain_head_value = "UNSEALED".to_string();
    if let Some(key) = ctx.key.clone() {
        match seal_receipt(cfg, &key, status, payload.clone()) {
            Ok(env) => {
                if let Some(s) = env.get("seal").and_then(|v| v.as_str()) {
                    chain_head_value = s.to_string();
                }
                log_line(
                    &cfg.state_dir,
                    &format!("sealed {what} for {job}: seal {}", env["seal"]),
                );
            }
            Err(e) => {
                chain_head_value = "SEAL-FAILED".to_string();
                log_line(&cfg.state_dir, &format!("seal failed for {job}: {e}"));
            }
        }
    } else {
        // GAP-FR-004: no key -> DRY-RUN-UNSEALED (plans + ledger
        // only, never a sealed receipt). Armed mode never reaches
        // here (key missing + armed = exit 1 at startup).
        log_line(&cfg.state_dir, &format!("unsealed mode: no key, {what} for {job} not sealed"));
        let _ = outbox_append(cfg, "factory.alert", 2, "remediator key unavailable (unsealed mode)");
    }
    let entry = serde_json::json!({
        "actor": ACTOR,
        "type": "factory-repair",
        "job": job,
        "summary": format!("{what} for {job} ({status})"),
        "detail": payload.to_string(),
        "chain_head": chain_head_value,
    });
    match ledger_append(cfg, entry) {
        Ok(line) => log_line(&cfg.state_dir, &format!("ledger: {line}")),
        Err(e) => log_line(
            &cfg.state_dir,
            &format!("ledger append failed for {job}: {e} (retried next sweep)"),
        ),
    }
}

fn alert_out(ctx: &mut Ctx, job: &str, msg: &str) {
    let cfg = ctx.cfg;
    let _ = outbox_append(cfg, "factory.alert", 2, &format!("job {job}: {msg}"));
    let entry = serde_json::json!({
        "actor": ACTOR,
        "type": "factory-repair",
        "job": job,
        "summary": format!("ALERT {job}: {msg}"),
        "detail": msg,
    });
    let _ = ledger_append(cfg, entry);
}

/// Execute one planner action (armed repair only). Returns a
/// human-readable record of what was done. `startup_death` (the
/// caller-computed phase flag) decides whether a relaunch is filed
/// under the startup budget or the running-repair budget.
fn execute_action(
    ctx: &mut Ctx,
    job: &str,
    job_dir: &str,
    action: &u5::RepairAction,
    target_override: &mut Option<String>,
    snap: &u1::JobSnapshot,
    startup_death: bool,
) -> Result<String, String> {
    let cfg = ctx.cfg;
    let now = unix_now();
    match action.kind {
        u5::ActionKind::Reconcile => {
            // Re-verify the scheduler is dead AT EXECUTION TIME
            // (SPEC §5.2: never reconcile under a live scheduler).
            // Per-job attribution (WO-CR-05): a live scheduler for
            // ANOTHER job does not block this job's reconcile —
            // but an unattributed scheduler does (UNKNOWN).
            match job_scheduler_state(cfg, job_dir) {
                JobScheduler::Alive(pid) => {
                    return Err(format!(
                        "scheduler pid {pid} alive for this job at execution time: reconcile refused (SPEC §5.2)"
                    ));
                }
                JobScheduler::Unknown => {
                    return Err(
                        "scheduler state unknown at execution time (unattributed schedulers running): reconcile refused"
                            .to_string(),
                    );
                }
                JobScheduler::Dead => {}
            }
            // Back up pre-repair state.json first (reversible).
            let backup_dir = format!("{}/reconcile-backups", cfg.state_dir);
            let _ = fs::create_dir_all(&backup_dir);
            let backup_path = format!("{backup_dir}/{job}-{now}.json");
            let sha = u7::backup_state(job_dir, &backup_path).map_err(|e| e.to_string())?;
            // Receipts authoritative: test_pass true -> done,
            // false -> failed; running + no receipt -> pending.
            // D-5 EXCEPTION: a failed unit with a LIVE
            // verify_reject record is SKIPPED — its receipt was
            // PROVEN false by a substantive Tier-2 REJECT, so
            // "receipts authoritative" does not apply to it
            // (SPEC §5.6, the reject-specific rule, governs over
            // §5.1's general rule: no path from a substantive
            // REJECT to the unit staying done). Skipping leaves
            // it failed for the next scan's rule-6 redispatch
            // instead of silently reverting the reject.
            let jc = ctx.counters.jobs.get(job).cloned().unwrap_or_default();
            let mut changes: Vec<(String, String)> = Vec::new();
            let mut skipped_rejects: Vec<String> = Vec::new();
            for u in &snap.units {
                match (&u.status, u.receipt.exists, u.receipt.test_pass) {
                    (u1::UnitStatus::Done, false, _) => {}
                    (u1::UnitStatus::Done, true, Some(false)) => {
                        changes.push((u.id.clone(), "failed".to_string()));
                    }
                    (u1::UnitStatus::Failed, true, Some(true)) => {
                        let rp = u.receipt_path.clone().unwrap_or_else(|| {
                            format!("{job_dir}/receipts/units/{}.receipt.json", u.id)
                        });
                        if live_verify_reject(&jc, &u.id, &rp) {
                            skipped_rejects.push(u.id.clone());
                        } else {
                            changes.push((u.id.clone(), "done".to_string()));
                        }
                    }
                    (u1::UnitStatus::Running, false, _) => {
                        changes.push((u.id.clone(), "pending".to_string()));
                    }
                    (u1::UnitStatus::Running, true, Some(true)) => {
                        changes.push((u.id.clone(), "done".to_string()));
                    }
                    (u1::UnitStatus::Running, true, Some(false)) => {
                        changes.push((u.id.clone(), "failed".to_string()));
                    }
                    (u1::UnitStatus::Pending, true, Some(true)) => {
                        changes.push((u.id.clone(), "done".to_string()));
                    }
                    (u1::UnitStatus::Pending, true, Some(false)) => {
                        changes.push((u.id.clone(), "failed".to_string()));
                    }
                    _ => {}
                }
            }
            if changes.is_empty() {
                // D-5: a skip-only reconcile is still "no changes"
                // (no repair mark — same as before), but the skip
                // is named in the action record, never silent.
                if skipped_rejects.is_empty() {
                    return Ok("reconcile: no changes needed".to_string());
                }
                return Ok(format!(
                    "reconcile: no changes needed (skipped verify_reject unit(s): {:?} — left failed for redispatch)",
                    skipped_rejects
                ));
            }
            let changed = u7::apply_statuses(job_dir, &changes).map_err(|e| e.to_string())?;
            mark_repair(ctx, job, "reconcile", None);
            let payload = serde_json::json!({
                "job": job, "action": "reconcile", "changed": changed,
                "skipped_verify_reject": skipped_rejects,
                "backup": backup_path, "backup_sha256": sha,
            });
            seal_and_ledger(ctx, job, "established", payload, "reconcile");
            if skipped_rejects.is_empty() {
                Ok(format!("reconcile: changed {:?}", changed))
            } else {
                Ok(format!(
                    "reconcile: changed {:?} (skipped verify_reject unit(s): {:?} — left failed for redispatch)",
                    changed, skipped_rejects
                ))
            }
        }
        u5::ActionKind::ResetUnit => {
            let unit = action
                .unit
                .clone()
                .ok_or_else(|| "ResetUnit without a unit".to_string())?;
            let report = u7::reset_unit(job_dir, &unit).map_err(|e| e.to_string())?;
            mark_repair(ctx, job, "reset-unit", Some(unit.clone()));
            // D-4: the reset CONSUMES the unit's verify_reject
            // record (the reject is spent by the re-dispatch it
            // triggered); a fresh reject re-records on the next
            // verify. Evidence attached by the planner (the
            // verifier's reasons, verbatim) is copied into the
            // sealed repair receipt (SPEC §5.6).
            let consumed = ctx
                .counters
                .jobs
                .get_mut(job)
                .map(|jc| jc.verify_rejects.remove(&unit).is_some())
                .unwrap_or(false);
            if consumed {
                ctx.counters_dirty = true;
            }
            let mut payload = serde_json::json!({
                "job": job, "action": "reset-unit", "unit": unit,
                "before": report.before, "after": report.after,
                "receipt_summary": report.receipt_summary,
                "verify_reject_consumed": consumed,
            });
            if !action.evidence.is_empty() {
                payload["evidence"] = serde_json::json!(&action.evidence);
            }
            seal_and_ledger(ctx, job, "established", payload, "reset-unit");
            if consumed {
                Ok(format!(
                    "reset-unit {unit}: failed -> pending (verify_reject consumed)"
                ))
            } else {
                Ok(format!("reset-unit {unit}: failed -> pending"))
            }
        }
        u5::ActionKind::Relaunch => {
            // 3-concurrent-scheduler cap (factory skill): never a 4th.
            let live = u3::liveness("/proc", &cfg.scheduler_binary, &cfg.worker_binary)
                .map_err(|e| format!("liveness re-check failed: {e}"))?;
            if live.scheduler_count >= 3 {
                return Err(format!(
                    "{} schedulers already running (cap 3): relaunch refused",
                    live.scheduler_count
                ));
            }
            let workorder = format!("{job_dir}/workorder.txt");
            let wo_bytes = fs::read(&workorder).map_err(|e| format!("workorder: {e}"))?;
            let input_hash = u6::sha256_hex(&wo_bytes);
            let spec = u8::LaunchSpec {
                binary: cfg.scheduler_binary.clone(),
                work_order: workorder,
                parallel: cfg.parallel,
                input_hash,
                timeout_secs: cfg.unit_timeout_secs,
                workdir: job_dir.to_string(),
                providers: cfg.providers.clone(),
                nvidia_model: cfg.nvidia_model.clone(),
                nvidia_fast_model: cfg.nvidia_fast_model.clone(),
                nvidia_medium_model: cfg.nvidia_medium_model.clone(),
            };
            let mut argv = u8::launch_argv(&spec);
            u8::check_command_allowed(&argv).map_err(|e| e.to_string())?;
            argv[0] = resolve_binary(&argv[0])?;
            let base_path = std::env::var("PATH").unwrap_or_default();
            let mut env = u8::launch_env(&spec, &cfg.cargo_bin, &base_path);
            if let Some(t) = target_override.take() {
                // SwitchTargetDir: fresh per-job target via env.
                // VERIFIED LIMIT (2026-11-20): the worker computes
                // CARGO_TARGET_DIR internally from the worktree name
                // (worker/mod.rs:1114) and OVERWRITES this for unit
                // test runs — the switch only affects the assembly
                // test run. Recorded, not hidden; the mechanism is
                // rework-lane scope.
                env.push(("CARGO_TARGET_DIR".to_string(), t.clone()));
                log_line(&cfg.state_dir, &format!("relaunch {job} with target override {t} (assembly tests only; worker overwrites for unit tests)"));
            }
            // DETACHED relaunch (WO-CR-03): own process group,
            // stdio to the job's scheduler.log, returns immediately
            // with the pid — never blocks the sweep. The pid +
            // launch time feed the startup-death computation.
            let log_path = format!("{job_dir}/scheduler.log");
            let launched = u8::launch_detached(&argv, job_dir, &log_path, &env)
                .map_err(|e| e.to_string())?;
            {
                let jc = ctx.counters.jobs.entry(job.to_string()).or_default();
                jc.scheduler_launched_ts = Some(now);
                jc.scheduler_launch_pid = Some(launched.pid);
            }
            ctx.counters_dirty = true;
            if !pid_alive(launched.pid) {
                return Err(format!(
                    "detached scheduler pid {} not alive immediately after launch (see {})",
                    launched.pid, log_path
                ));
            }
            // Startup-phase relaunches file under the SEPARATE
            // startup budget (WO-CR-09), not repairs_24h.
            let kind = if startup_death {
                "relaunch-startup"
            } else {
                "relaunch"
            };
            mark_repair(ctx, job, kind, None);
            let payload = serde_json::json!({
                "job": job, "action": "relaunch",
                "pid": launched.pid, "log": log_path,
                "startup_death": startup_death,
            });
            seal_and_ledger(ctx, job, "established", payload, "relaunch");
            Ok(format!(
                "relaunch: detached scheduler pid {} (log {})",
                launched.pid, log_path
            ))
        }
        u5::ActionKind::Redispatch => {
            let unit = action
                .unit
                .clone()
                .ok_or_else(|| "Redispatch without a unit".to_string())?;
            // D-3: the planner emits [ResetUnit, Redispatch], so
            // the unit's status at THIS point decides whether the
            // internal reset runs. reset_unit refuses non-failed
            // units (SPEC §5.5 race guard — never weakened), so a
            // blind re-reset always errors and the relaunch never
            // runs. Read the CURRENT status first: failed -> reset
            // then relaunch; pending -> the standalone ResetUnit
            // already did it, skip the reset and relaunch; any
            // other status (done/running/unknown) is an error.
            let snap_now = u1::snapshot(job_dir).map_err(|e| e.to_string())?;
            let status = snap_now
                .units
                .iter()
                .find(|u| u.id == unit)
                .map(|u| u.status)
                .ok_or_else(|| format!("redispatch: unknown unit {unit}"))?;
            let r1 = match status {
                u1::UnitStatus::Failed => {
                    let reset = u5::RepairAction {
                        kind: u5::ActionKind::ResetUnit,
                        job: job.to_string(),
                        unit: Some(unit.clone()),
                        reason: action.reason.clone(),
                        evidence: action.evidence.clone(),
                        params: serde_json::Value::Null,
                    };
                    execute_action(
                        ctx,
                        job,
                        job_dir,
                        &reset,
                        target_override,
                        snap,
                        startup_death,
                    )?
                }
                u1::UnitStatus::Pending => {
                    "reset already done (unit already pending)".to_string()
                }
                other => {
                    return Err(format!(
                        "redispatch: unit {unit} is {other:?}, want failed or pending"
                    ));
                }
            };
            let relaunch = u5::RepairAction {
                kind: u5::ActionKind::Relaunch,
                job: job.to_string(),
                unit: None,
                reason: action.reason.clone(),
                evidence: action.evidence.clone(),
                params: serde_json::Value::Null,
            };
            let r2 = execute_action(
                ctx,
                job,
                job_dir,
                &relaunch,
                target_override,
                snap,
                startup_death,
            )?;
            ctx.counters
                .jobs
                .entry(job.to_string())
                .or_default()
                .redispatches
                .push(unit);
            Ok(format!("redispatch: {r1}; {r2}"))
        }
        u5::ActionKind::FreeTargets => {
            // Params-driven (WO-CR-04): the planner owns the cap
            // (params.max_bytes); the CLI hard cap still applies.
            let planner_cap = action
                .params
                .get("max_bytes")
                .and_then(|v| v.as_u64())
                .unwrap_or(MAX_FREE_BYTES_PER_JOB);
            let cap = planner_cap.min(MAX_FREE_BYTES_PER_JOB);
            let (freed, skipped) = free_targets(ctx, job, job_dir, cap)?;
            if freed == 0 {
                // D-1: a freed==0 error names the skipped
                // candidates + reasons, so the receipt shows why
                // nothing was freeable.
                let detail = if skipped.is_empty() {
                    "no allowlisted candidate freed anything".to_string()
                } else {
                    format!(
                        "no allowlisted candidate freed anything; skipped: {}",
                        skipped
                            .iter()
                            .map(|(p, r)| format!("{p} ({r})"))
                            .collect::<Vec<_>>()
                            .join("; ")
                    )
                };
                return Err(format!("free-targets: {detail}"));
            }
            mark_repair(ctx, job, "free-targets", None);
            let payload = serde_json::json!({
                "job": job, "action": "free-targets",
                "freed_bytes": freed, "cap_bytes": cap,
                "skipped": skipped.iter().map(|(p, r)| serde_json::json!({"path": p, "reason": r})).collect::<Vec<_>>(),
            });
            seal_and_ledger(ctx, job, "established", payload, "free-targets");
            if skipped.is_empty() {
                Ok(format!("free-targets: freed {freed} bytes"))
            } else {
                Ok(format!(
                    "free-targets: freed {freed} bytes (skipped {}: {})",
                    skipped.len(),
                    skipped
                        .iter()
                        .map(|(p, r)| format!("{p} ({r})"))
                        .collect::<Vec<_>>()
                        .join("; ")
                ))
            }
        }
        u5::ActionKind::SweepTmp => {
            // Orphaned-temp sweep (SPEC §5.9): delete ONLY files
            // the planner named, and only when the owning pid is
            // dead AND the file is older than TMP_SWEEP_MIN_AGE_SECS
            // at execution time (the planner's snapshot may be
            // stale — a live pid or a fresh file aborts that
            // entry). SweepTmp does NOT count against the repair
            // budget (it is housekeeping, not a repair).
            let files: Vec<String> = action
                .params
                .get("files")
                .and_then(|v| v.as_array())
                .map(|a| {
                    a.iter()
                        .filter_map(|v| v.as_str().map(|s| s.to_string()))
                        .collect()
                })
                .unwrap_or_default();
            let mut swept: Vec<String> = Vec::new();
            let mut skipped: Vec<String> = Vec::new();
            for name in files {
                if !name.starts_with("state.tmp-") || name.contains('/') {
                    skipped.push(format!("{name} (not a tmp name)"));
                    continue;
                }
                let path = format!("{job_dir}/{name}");
                let pid: Option<i64> = name
                    .strip_prefix("state.tmp-")
                    .and_then(|s| s.parse::<i64>().ok());
                let Some(pid) = pid else {
                    skipped.push(format!("{name} (unparsable pid)"));
                    continue;
                };
                if pid_alive(pid) {
                    skipped.push(format!("{name} (pid {pid} alive)"));
                    continue;
                }
                let age = fs::metadata(&path)
                    .and_then(|m| m.modified())
                    .ok()
                    .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                    .map(|d| now - d.as_secs() as i64)
                    .unwrap_or(0);
                if age < TMP_SWEEP_MIN_AGE_SECS {
                    skipped.push(format!("{name} ({age}s old, too fresh)"));
                    continue;
                }
                match fs::remove_file(&path) {
                    Ok(()) => swept.push(name),
                    Err(e) => skipped.push(format!("{name} (remove failed: {e})")),
                }
            }
            let payload = serde_json::json!({
                "job": job, "action": "sweep-tmp",
                "swept": swept, "skipped": skipped,
            });
            seal_and_ledger(ctx, job, "established", payload, "sweep-tmp");
            Ok(format!(
                "sweep-tmp: swept {} file(s), skipped {}",
                swept.len(),
                skipped.len()
            ))
        }
        u5::ActionKind::SwitchTargetDir => {
            // Fresh per-job target dir (never shared across jobs).
            let mut n = 2;
            let fresh = loop {
                let cand = format!("{}/shared-target/{job}-r{n}", cfg.factory_root);
                if !std::path::Path::new(&cand).exists() {
                    break cand;
                }
                n += 1;
            };
            *target_override = Some(fresh.clone());
            Ok(format!("switch-target-dir: next relaunch uses {fresh}"))
        }
        u5::ActionKind::WaitGreenWindow => Ok("wait-green-window: re-probe next sweep".to_string()),
        u5::ActionKind::VerifyReceipt => {
            let unit = action
                .unit
                .clone()
                .ok_or_else(|| "VerifyReceipt without a unit".to_string())?;
            let key = ctx.key.clone();
            let outcome =
                verify_receipt(cfg, key.as_deref(), job, &unit).map_err(|e| e.to_string())?;
            // D-4 (SPEC §5.6): the outcome is sealed + ledged, not
            // stdout-only. Substantive condition matches the
            // `verify` command's exit-2 rule: !tier1_pass ||
            // tier2_substantive. On substantive: the unit must NOT
            // stay done — mark it failed and record the reject
            // durably (receipt sha + verbatim reasons) so the next
            // scan re-dispatches it as class `verify_reject`.
            let substantive = !outcome.tier1_pass || outcome.tier2_substantive;
            let mut marked_failed = false;
            if substantive {
                // Lane B (Lane A wart fix): compute the receipt
                // sha BEFORE marking the unit failed — a failed
                // read must error out with the unit still done,
                // never leave it failed with no reject recorded.
                let receipt_path =
                    format!("{job_dir}/receipts/units/{unit}.receipt.json");
                let receipt_sha = fs::read(&receipt_path)
                    .map(|b| u6::sha256_hex(&b))
                    .map_err(|e| format!("receipt unreadable for sha: {e}"))?;
                let changed =
                    u7::apply_statuses(job_dir, &[(unit.clone(), "failed".to_string())])
                        .map_err(|e| e.to_string())?;
                if changed.iter().any(|c| c == &unit) {
                    marked_failed = true;
                }
                let reasons = format!(
                    "tier1_detail: {} | tier2_verdict: {} tier2_detail: {}",
                    outcome.tier1_detail, outcome.tier2_verdict, outcome.tier2_detail
                );
                ctx.counters
                    .jobs
                    .entry(job.to_string())
                    .or_default()
                    .verify_rejects
                    .insert(
                        unit.clone(),
                        VerifyReject {
                            receipt_sha,
                            reasons,
                            ts: now,
                        },
                    );
                ctx.counters_dirty = true;
            }
            mark_repair(ctx, job, "verify-receipt", Some(unit.clone()));
            let payload = serde_json::json!({
                "job": job, "action": "verify-receipt", "unit": unit,
                "tier1_pass": outcome.tier1_pass,
                "tier1_detail": outcome.tier1_detail.clone(),
                "tier2_verdict": outcome.tier2_verdict.clone(),
                "tier2_substantive": outcome.tier2_substantive,
                "tier2_detail": outcome.tier2_detail.clone(),
                "substantive": substantive,
                "marked_failed": marked_failed,
            });
            seal_and_ledger(ctx, job, "established", payload, "verify-receipt");
            if substantive {
                Ok(format!(
                    "verify-receipt {unit}: tier1_pass={} ({}) tier2={} substantive={} ({}) — substantive reject: unit marked failed, reject recorded",
                    outcome.tier1_pass,
                    outcome.tier1_detail,
                    outcome.tier2_verdict,
                    outcome.tier2_substantive,
                    outcome.tier2_detail
                ))
            } else {
                Ok(format!(
                    "verify-receipt {unit}: tier1_pass={} ({}) tier2={} substantive={} ({})",
                    outcome.tier1_pass,
                    outcome.tier1_detail,
                    outcome.tier2_verdict,
                    outcome.tier2_substantive,
                    outcome.tier2_detail
                ))
            }
        }
        u5::ActionKind::AlertParent => {
            alert_out(ctx, job, &action.reason);
            Ok(format!("alert-parent: {}", action.reason))
        }
    }
}

fn mark_repair(ctx: &mut Ctx, job: &str, kind: &str, unit: Option<String>) {
    ctx.counters
        .jobs
        .entry(job.to_string())
        .or_default()
        .repairs
        .push(RepairMark {
            ts: unix_now(),
            kind: kind.to_string(),
            unit,
        });
    ctx.counters_dirty = true;
}

/// Free rebuildable post-boot target dirs (SPEC §5.4 rule 1).
/// Allowlist ONLY: shared-target/<job>/debug/incremental/ and
/// jobs/<job>/assembly/target/. Never a live job's target dir
/// (liveness = any non-terminal job's target dir, conservative).
/// Cap 500MB per sweep per job. Every deletion recorded BEFORE it
/// happens (plan-then-act).
///
/// Returns (freed_bytes, skipped): a candidate the executor gate
/// refuses (D-1) is SKIPPED — recorded as (path, reason) — and
/// the loop continues to the next candidate instead of aborting
/// the whole action (SPEC §5.4: "live skipped").
fn free_targets(
    ctx: &mut Ctx,
    job: &str,
    job_dir: &str,
    cap: u64,
) -> Result<(u64, Vec<(String, String)>), String> {
    let cfg = ctx.cfg;
    let now = unix_now();
    // Live target dirs: every non-terminal job's shared target.
    let mut live: Vec<String> = Vec::new();
    if let Ok(rd) = fs::read_dir(&cfg.jobs_dir) {
        for entry in rd.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            let jd = format!("{}/{}", cfg.jobs_dir, name);
            if let Ok(snap) = u1::snapshot(&jd) {
                if snap.has_pending || snap.has_running || snap.any_failed {
                    live.push(format!("{}/shared-target/{}", cfg.factory_root, name));
                }
            }
        }
    }
    let candidates = vec![
        format!("{}/shared-target/{job}/debug/incremental", cfg.factory_root),
        format!("{job_dir}/assembly/target"),
    ];
    // Selection (WO-CR-10, SPEC §5.4): largest-first, live skipped
    // (a live job's target, or a dir modified within 300s), capped.
    let mut cands: Vec<(String, u64, bool)> = Vec::new();
    let mut skipped: Vec<(String, String)> = Vec::new();
    for cand in candidates {
        if !std::path::Path::new(&cand).exists() {
            continue;
        }
        // Executor gate: under shared-target/ or assembly/target/,
        // not a root, not live. D-1: a refused candidate is
        // SKIPPED (recorded with its reason), never an abort —
        // the incremental dir of a non-terminal job is always
        // live, and its presence must not poison the other
        // candidate.
        if let Err(e) = u8::check_free_path(&cand, &cfg.factory_root, &live) {
            skipped.push((cand, e.to_string()));
            continue;
        }
        let size = dir_size(&cand);
        let age = fs::metadata(&cand)
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| now - d.as_secs() as i64)
            .unwrap_or(i64::MAX);
        cands.push((cand, size, age < 300));
    }
    let plan = select_free_targets(&cands, cap);
    let freed_total: u64 = plan.iter().map(|(_, b)| b).sum();
    // Record the plan BEFORE deleting (crash leaves intent on record).
    let payload = serde_json::json!({
        "job": job, "action": "free-targets-plan",
        "plan": plan.iter().map(|(p, s)| serde_json::json!({"path": p, "bytes": s})).collect::<Vec<_>>(),
        "skipped": skipped.iter().map(|(p, r)| serde_json::json!({"path": p, "reason": r})).collect::<Vec<_>>(),
        "cap_bytes": cap,
    });
    seal_and_ledger(ctx, job, "claimed", payload, "free-targets plan");
    // Free ONE, re-probe, stop at green (SPEC §5.4).
    let target_dir = format!("{}/shared-target/{job}", cfg.factory_root);
    let mut freed: u64 = 0;
    for (path, bytes) in &plan {
        let argv = vec!["rm".to_string(), "-rf".to_string(), path.clone()];
        let res = run_guarded(&argv, &cfg.state_dir, 120, &[])?;
        if res.exit_code != 0 {
            return Err(format!("rm -rf {path} exit {}", res.exit_code));
        }
        freed += bytes;
        let green_now = [u4::probe(job_dir), u4::probe(&target_dir)]
            .iter()
            .all(|r| matches!(r, Ok(pr) if pr.verdict == u4::ProbeVerdict::Green));
        if green_now {
            break;
        }
    }
    let _ = freed_total;
    Ok((freed, skipped))
}

fn dir_size(path: &str) -> u64 {
    let mut total: u64 = 0;
    let mut stack = vec![path.to_string()];
    let mut seen = 0usize;
    while let Some(p) = stack.pop() {
        seen += 1;
        if seen > 100_000 {
            break; // bound the walk
        }
        let Ok(md) = fs::symlink_metadata(&p) else {
            continue;
        };
        if md.is_dir() {
            if let Ok(rd) = fs::read_dir(&p) {
                for e in rd.flatten() {
                    stack.push(e.path().to_string_lossy().into_owned());
                }
            }
        } else {
            total += md.len();
        }
    }
    total
}

// --- CLI entry ---------------------------------------------------------

fn load_config(path: &str) -> Result<Config, String> {
    let text = fs::read_to_string(path).map_err(|e| format!("config unreadable: {e}"))?;
    serde_json::from_str(&text).map_err(|e| format!("config invalid: {e}"))
}

fn armed_file_path(armed_file_override: Option<&str>) -> String {
    if let Some(p) = armed_file_override {
        return p.to_string();
    }
    let home = std::env::var("HOME").unwrap_or_default();
    format!("{home}/workspace/factory-remediator/ARMED")
}

fn usage() -> ! {
    eprintln!("usage: factory-remediator --config <config.json> [--armed] [--armed-file <path>] <command> [args]");
    eprintln!("  check --job <name>     scan one job (detect + plan + report, never executes)");
    eprintln!("  sweep                  scan all jobs in jobs_dir (detect + plan + report)");
    eprintln!("  repair --job <name>    scan + execute the plan when armed (dry-run otherwise)");
    eprintln!("  verify --job <n> --unit <u>  D6 receipt verification (Tier 1 + Tier 2)");
    eprintln!("  daemon                 heartbeat touch + one sweep cycle (no internal timer)");
    eprintln!("armed mode requires BOTH --armed AND the ARMED file; either missing -> dry-run.");
    std::process::exit(1);
}

fn parse_flags(args: &[String]) -> (Vec<String>, HashMap<String, String>, HashSet<String>) {
    let mut pos = Vec::new();
    let mut kv = HashMap::new();
    let mut flags = HashSet::new();
    let mut i = 0;
    while i < args.len() {
        let a = &args[i];
        if let Some(name) = a.strip_prefix("--") {
            // Boolean flags take no value; value flags take the next arg.
            if name == "armed" {
                flags.insert(name.to_string());
                i += 1;
            } else if i + 1 < args.len() {
                kv.insert(name.to_string(), args[i + 1].clone());
                i += 2;
            } else {
                kv.insert(name.to_string(), String::new());
                i += 1;
            }
        } else {
            pos.push(a.clone());
            i += 1;
        }
    }
    (pos, kv, flags)
}

fn list_jobs(jobs_dir: &str) -> Vec<String> {
    let Ok(rd) = fs::read_dir(jobs_dir) else {
        return Vec::new();
    };
    let mut jobs: Vec<String> = rd
        .flatten()
        .filter(|e| e.path().is_dir())
        .filter(|e| e.path().join("state.json").exists())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    jobs.sort();
    jobs
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let (pos, kv, flags) = parse_flags(&args);
    let Some(config_path) = kv.get("config") else {
        usage();
    };
    let cfg = match load_config(config_path) {
        Ok(c) => c,
        Err(e) => die(&e),
    };
    if cfg.actor != ACTOR {
        log_line(&cfg.state_dir, &format!("config actor is {:?}, want {ACTOR}", cfg.actor));
    }
    let _ = fs::create_dir_all(&cfg.state_dir);
    let _ = fs::create_dir_all(format!("{}/reconcile-backups", cfg.state_dir));
    let _ = fs::create_dir_all(format!("{}/receipt-backups", cfg.state_dir));
    let _ = fs::create_dir_all(spool_dir(&cfg.state_dir));

    // Arming: BOTH --armed AND the ARMED file, else dry-run (SPEC §1).
    let armed_file = armed_file_path(kv.get("armed-file").map(|s| s.as_str()));
    let armed = flags.contains("armed") && std::path::Path::new(&armed_file).exists();
    if flags.contains("armed") && !armed {
        log_line(&cfg.state_dir, "armed flag set but ARMED file missing: dry-run");
    }
    let mode = if armed { "armed" } else { "dry-run" };

    // Key: required for sealing. Missing in armed mode = exit 1
    // (fail-closed: no sealed receipts, no repairs). Missing in
    // dry-run = DRY-RUN-UNSEALED (GAP-FR-004): plans + ledger only.
    let key = match read_sig_key(&cfg.key_path) {
        Ok(k) => Some(k),
        Err(e) => {
            if armed {
                die(&format!("armed mode but {e}"));
            }
            log_line(&cfg.state_dir, &format!("key unavailable, unsealed mode: {e}"));
            None
        }
    };

    let Some(command) = pos.first().map(|s| s.as_str()) else {
        usage();
    };

    // Startup chain audit (WO-CR-08): never seal onto a broken
    // chain. Armed + corrupt = fail-closed exit 1 (no repairs
    // without receipts). Dry-run + corrupt = continue unsealed
    // with an alert (the audit itself is the finding). A torn
    // tail is truncated with a ledger record + an outbox alert.
    let mut key = key;
    let audit = audit_chain(&cfg, key.as_deref());
    log_line(&cfg.state_dir, &format!("chain audit: {} — {}", audit.status, audit.detail));
    if !audit.sealed_ok {
        if armed {
            die(&format!("receipt chain not sealable: {}", audit.detail));
        }
        let _ = outbox_append(&cfg, "factory.alert", 2, &format!("receipt chain not sealable: {}", audit.detail));
        key = None;
    }
    if audit.status == "torn-tail-truncated" {
        let entry = serde_json::json!({
            "actor": ACTOR,
            "type": "factory-repair",
            "job": "-",
            "summary": "receipt chain torn tail truncated",
            "detail": audit.detail,
            "chain_head": chain_head(&format!("{}/receipts.jsonl", cfg.state_dir)),
        });
        let _ = ledger_append(&cfg, entry);
        let _ = outbox_append(&cfg, "factory.alert", 2, &audit.detail);
    }
    // Drain the spool onto the (audited) chain, if sealable.
    if let Some(k) = key.as_deref() {
        let (drained, left) = drain_spool(&cfg, k);
        if drained > 0 {
            log_line(&cfg.state_dir, &format!("spool drained: {drained} envelope(s) re-sealed onto the chain"));
        }
        if !left.is_empty() {
            log_line(&cfg.state_dir, &format!("spool files left unparseable: {}", left.join(", ")));
            let _ = outbox_append(&cfg, "factory.alert", 2, &format!("spool files left unparseable: {}", left.join(", ")));
        }
    }

    let mut ctx = Ctx {
        cfg: &cfg,
        key,
        armed,
        counters: load_counters(&cfg.state_dir),
        counters_dirty: false,
    };

    let mut result = serde_json::json!({
        "command": command,
        "mode": mode,
        "jobs": [],
        "findings": [],
        "alerts": [],
        "actions_taken": [],
    });
    let mut exit_code = 0;
    match command {
        "check" | "repair" => {
            let Some(job) = kv.get("job") else {
                usage();
            };
            let execute = command == "repair";
            let outcome = scan_job(&mut ctx, job, execute);
            if outcome.needs_attention {
                exit_code = 2;
            }
            result["jobs"] = serde_json::json!([outcome.job]);
            result["findings"] = serde_json::json!(outcome.findings);
            result["alerts"] = serde_json::json!(outcome.alerts);
            result["actions_taken"] = serde_json::json!(outcome.actions_taken);
        }
        "sweep" | "daemon" => {
            if command == "daemon" {
                // Heartbeat touch; the guard watch re-invokes us.
                // No internal timer (SPEC §8).
                let hb = format!("{}/heartbeat", cfg.state_dir);
                if fs::write(&hb, format!("{}\n", unix_now())).is_err() {
                    eprintln!("ERROR: cannot touch heartbeat");
                    std::process::exit(3);
                }
            }
            let jobs = list_jobs(&cfg.jobs_dir);
            let mut findings = Vec::new();
            let mut alerts = Vec::new();
            let mut actions = Vec::new();
            for job in &jobs {
                let outcome = scan_job(&mut ctx, job, false);
                if outcome.needs_attention {
                    exit_code = 2;
                }
                findings.extend(outcome.findings);
                alerts.extend(outcome.alerts);
                actions.extend(outcome.actions_taken);
            }
            result["jobs"] = serde_json::json!(jobs);
            result["findings"] = serde_json::json!(findings);
            result["alerts"] = serde_json::json!(alerts);
            result["actions_taken"] = serde_json::json!(actions);
        }
        "verify" => {
            let (Some(job), Some(unit)) = (kv.get("job"), kv.get("unit")) else {
                usage();
            };
            let key = ctx.key.clone();
            match verify_receipt(&cfg, key.as_deref(), job, unit) {
                Ok(o) => {
                    result["tier1_pass"] = serde_json::json!(o.tier1_pass);
                    result["tier1_detail"] = serde_json::json!(o.tier1_detail);
                    result["tier2_verdict"] = serde_json::json!(o.tier2_verdict);
                    result["tier2_substantive"] = serde_json::json!(o.tier2_substantive);
                    result["tier2_detail"] = serde_json::json!(o.tier2_detail);
                    // A substantive Tier-2 reject or a Tier-1
                    // disagreement needs attention (re-dispatch);
                    // shape-only rejects do not (SPEC §4.2).
                    if !o.tier1_pass || o.tier2_substantive {
                        exit_code = 2;
                    }
                }
                Err(e) => {
                    result["alerts"] = serde_json::json!([format!("verify failed: {e}")]);
                    exit_code = 2;
                }
            }
            result["jobs"] = serde_json::json!([job]);
        }
        _ => usage(),
    }

    if ctx.counters_dirty {
        if let Err(e) = save_counters(&cfg.state_dir, &ctx.counters) {
            log_line(&cfg.state_dir, &format!("counters save failed: {e}"));
        }
    }
    result["exit"] = serde_json::json!(exit_code);
    emit_result(&result);
    std::process::exit(exit_code);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stat_ppid_pgrp_parses_paren_comm() {
        // "123 (my proc (x)) S 1 2 3 4 ..." — comm has a space and
        // a paren; fields after the LAST ')': S(3) 1(4=ppid)
        // 2(5=pgrp) ...
        let line = "123 (my proc (x)) S 1 2 3 4 5 6 7 8 9 10 11 100 200 0 0";
        assert_eq!(parse_stat_ppid_pgrp(line), Some((1, 2)));
    }

    #[test]
    fn stat_ppid_pgrp_rejects_short() {
        assert_eq!(parse_stat_ppid_pgrp("123 (x) S"), None);
        assert_eq!(parse_stat_ppid_pgrp("no parens here"), None);
    }

    #[test]
    fn guard_group_kill_only_when_leader() {
        // pgid == pid -> group kill allowed.
        assert_eq!(decide_kill_target(100, 100), KillTarget::Group(100));
        // Shared launcher group (pgid != pid) -> pid-only, NEVER
        // kill(-pgid) into the launcher's group (F-1).
        assert_eq!(decide_kill_target(100, 50), KillTarget::PidOnly(100));
        // Unknown pgrp -> pid-only (fail-closed).
        assert_eq!(decide_kill_target(100, -1), KillTarget::PidOnly(100));
        assert_eq!(decide_kill_target(100, 0), KillTarget::PidOnly(100));
    }

    #[test]
    fn scan_proc_fixture_tree() {
        // Fixture /proc tree under the crate's target dir (never
        // /tmp — Zack's standing order). Layout mirrors u3's tests.
        let root = format!(
            "target/test-fixtures/scan_proc_{}_{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        );
        let _ = fs::create_dir_all(format!("{root}/100"));
        let _ = fs::create_dir_all(format!("{root}/200"));
        let dummy = format!("{root}/dummy-bin");
        let _ = fs::write(&dummy, b"x");
        let dummy_abs = fs::canonicalize(&dummy).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            let _ = symlink(&dummy_abs, format!("{root}/100/exe"));
            let _ = symlink(&dummy_abs, format!("{root}/200/exe"));
        }
        let _ = fs::write(
            format!("{root}/100/cmdline"),
            b"organelle-factory\0--workdir\0/jobs/j1\0",
        );
        let _ = fs::write(
            format!("{root}/100/stat"),
            "100 (organelle-factory) S 1 100 100 0 0 0 0 0 0 0 0 0 0 0",
        );
        let _ = fs::write(format!("{root}/200/cmdline"), b"other\0");
        let _ = fs::write(
            format!("{root}/200/stat"),
            "200 (other) S 100 100 100 0 0 0 0 0 0 0 0 0 0 0",
        );
        let procs = scan_proc(&root);
        assert_eq!(procs.len(), 2);
        let p100 = procs.iter().find(|p| p.pid == 100).unwrap();
        assert_eq!(p100.ppid, 1);
        assert_eq!(p100.pgrp, 100);
        assert!(p100.cmdline.contains("--workdir"));
        let p200 = procs.iter().find(|p| p.pid == 200).unwrap();
        assert_eq!(p200.ppid, 100);
        // Group-leader check on the fixture: pid 100 IS its own
        // group leader; pid 200 is NOT (pgrp 100 != 200).
        assert_eq!(
            decide_kill_target(p100.pid, p100.pgrp),
            KillTarget::Group(100)
        );
        assert_eq!(
            decide_kill_target(p200.pid, p200.pgrp),
            KillTarget::PidOnly(200)
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn counters_24h_window() {
        let now = 1_000_000;
        let marks = vec![
            RepairMark {
                ts: now - 100,
                kind: "reconcile".to_string(),
                unit: None,
            },
            RepairMark {
                ts: now - 90_000,
                kind: "reset-unit".to_string(),
                unit: Some("u2".to_string()),
            },
        ];
        assert_eq!(count_24h(&marks, now), 1);
        assert_eq!(count_kills_24h(&[now - 10, now - 100_000], now), 1);
    }

    #[test]
    fn probe_verdict_strings_match_planner() {
        assert_eq!(probe_verdict_str(u4::ProbeVerdict::Green), "green");
        assert_eq!(probe_verdict_str(u4::ProbeVerdict::RedEdquot), "red_edquot");
        assert_eq!(probe_verdict_str(u4::ProbeVerdict::RedEperm), "red_eperm");
        assert_eq!(probe_verdict_str(u4::ProbeVerdict::RedOther), "red_other");
    }

    #[test]
    fn class_snake_names_match_planner() {
        assert_eq!(class_snake(u2::FailureClass::TestFail), "test_fail");
        assert_eq!(class_snake(u2::FailureClass::EnvironmentIo), "environment_io");
        assert_eq!(class_snake(u2::FailureClass::Unknown), "unknown");
    }

    fn fixture_root(name: &str) -> String {
        format!(
            "target/test-fixtures/{}_{}_{}",
            name,
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        )
    }

    #[test]
    fn group_kill_on_timeout_kills_grandchild() {
        // WO-CR-01: a timed-out stub spawns a sleeping grandchild
        // in the same group; run_timeout kills the direct child
        // only, and the group kill must take the orphan too.
        let root = fixture_root("group_kill");
        let _ = fs::create_dir_all(&root);
        // Absolute paths: run_timeout spawns with cwd=root, so a
        // relative stub path would not resolve from there.
        let root = fs::canonicalize(&root)
            .unwrap()
            .to_string_lossy()
            .into_owned();
        let stub = format!("{root}/stub.sh");
        let _ = fs::write(&stub, "#!/bin/sh\nsleep 30 &\nwait\n");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&stub, fs::Permissions::from_mode(0o755));
        }
        let argv = vec![stub.clone()];
        let res = u8::run_timeout(&argv, &root, 1, &[]).expect("run_timeout");
        assert!(res.timed_out, "stub must time out");
        assert!(res.pgid > 0, "ExecResult must carry the pgid");
        let pgid = res.pgid;
        // The orphan sleep survives the direct-child kill (the
        // load-81 shape): at least one proc still has this pgrp.
        assert!(
            scan_proc("/proc").iter().any(|p| p.pgrp == pgid),
            "grandchild must survive the direct-child kill"
        );
        assert!(kill_timed_out_group(pgid), "group kill must clear the pgrp");
        assert!(
            !scan_proc("/proc").iter().any(|p| p.pgrp == pgid),
            "no process may remain in the killed group"
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn attribute_scheduler_to_job() {
        // WO-CR-05: exe-link identity + cmdline --workdir.
        let root = fixture_root("attribute");
        let _ = fs::create_dir_all(&root);
        let dummy = format!("{root}/organelle-factory");
        let _ = fs::write(&dummy, b"x");
        let canon = fs::canonicalize(&dummy).unwrap().to_string_lossy().into_owned();
        let procs = vec![
            ProcEntry {
                pid: 10,
                ppid: 1,
                pgrp: 10,
                exe_realpath: canon.clone(),
                cmdline: "organelle-factory --workdir /jobs/other".to_string(),
            },
            ProcEntry {
                pid: 20,
                ppid: 1,
                pgrp: 20,
                exe_realpath: canon.clone(),
                cmdline: "organelle-factory --workdir /jobs/j1".to_string(),
            },
            ProcEntry {
                pid: 30,
                ppid: 1,
                pgrp: 30,
                exe_realpath: "/bin/bash".to_string(),
                cmdline: "bash --workdir /jobs/j1".to_string(),
            },
        ];
        assert_eq!(attribute_scheduler(&procs, &dummy, "/jobs/j1"), Some(20));
        // Another job's scheduler does not attribute to j1.
        assert_eq!(attribute_scheduler(&procs, &dummy, "/jobs/j9"), None);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn quiescence_filters_fresh_running_receipt() {
        // WO-CR-10: a running_with_receipt drift whose receipt is
        // 10s old is the completion transient, not drift; a 1000s
        // old one is drift; other drift kinds pass through.
        let now = 1_000_000;
        let snap = u1::JobSnapshot {
            job: "j1".to_string(),
            units: vec![
                u1::UnitSnapshot {
                    id: "u1".to_string(),
                    status: u1::UnitStatus::Running,
                    worktree: None,
                    receipt_path: None,
                    receipt: u1::ReceiptInfo {
                        exists: true,
                        test_pass: Some(true),
                        valence: Some("Positive".to_string()),
                        mtime_unix: Some(now - 10),
                    },
                },
                u1::UnitSnapshot {
                    id: "u2".to_string(),
                    status: u1::UnitStatus::Running,
                    worktree: None,
                    receipt_path: None,
                    receipt: u1::ReceiptInfo {
                        exists: true,
                        test_pass: Some(true),
                        valence: Some("Positive".to_string()),
                        mtime_unix: Some(now - 1000),
                    },
                },
            ],
            drifts: vec![
                u1::Drift {
                    unit_id: "u1".to_string(),
                    kind: "running_with_receipt".to_string(),
                    detail: "fresh".to_string(),
                },
                u1::Drift {
                    unit_id: "u2".to_string(),
                    kind: "running_with_receipt".to_string(),
                    detail: "stale".to_string(),
                },
                u1::Drift {
                    unit_id: "u3".to_string(),
                    kind: "done_without_receipt".to_string(),
                    detail: "other".to_string(),
                },
            ],
            state_mtime_unix: now - 5,
            all_done: false,
            any_failed: false,
            has_pending: false,
            has_running: true,
            orphan_tmp_files: vec![],
        };
        let (kept, suppressed) = apply_quiescence(&snap, now);
        assert_eq!(kept.len(), 2);
        assert!(kept.iter().any(|d| d.unit_id == "u2"));
        assert!(kept.iter().any(|d| d.unit_id == "u3"));
        assert_eq!(suppressed.len(), 1);
        assert!(suppressed[0].contains("u1"));
    }

    #[test]
    fn free_selection_largest_first_skips_live() {
        // WO-CR-10: largest-first, live skipped, cap respected;
        // an oversized candidate is skipped, a smaller one fits.
        let cands = vec![
            ("a".to_string(), 300_000_000u64, false),
            ("b".to_string(), 100_000_000u64, false),
            ("c".to_string(), 400_000_000u64, true),
            ("d".to_string(), 250_000_000u64, false),
        ];
        let sel = select_free_targets(&cands, 500_000_000);
        assert_eq!(
            sel,
            vec![
                ("a".to_string(), 300_000_000u64),
                ("b".to_string(), 100_000_000u64),
            ]
        );
    }

    #[test]
    fn free_targets_skips_live_candidate_frees_assembly() {
        // D-1 regression: a live incremental candidate (the job is
        // non-terminal, so its shared-target dir is live) must be
        // SKIPPED with its reason recorded — not abort the action —
        // and the freeable assembly/target candidate must be freed.
        // D-2 rides along: assembly/target is exactly 3 comps.
        let root = fixture_root("free_targets_skip_live");
        let _ = fs::create_dir_all(&root);
        // Absolute paths (Lane B): free_targets runs `rm -rf`
        // with cwd=state_dir, so a relative candidate path would
        // resolve against the wrong dir — rm -rf exits 0 on the
        // nonexistent path, the bytes get counted as freed, and
        // the dir survives. That is exactly how this test failed
        // in the Lane B baseline (138/139).
        let root = fs::canonicalize(&root)
            .unwrap()
            .to_string_lossy()
            .into_owned();
        let factory_root = format!("{root}/factory");
        let jobs_dir = format!("{factory_root}/jobs");
        let job_dir = format!("{jobs_dir}/j1");
        let state_dir = format!("{root}/state");
        let _ = fs::create_dir_all(&job_dir);
        let _ = fs::create_dir_all(&state_dir);
        // Non-terminal job (pending unit) => j1's shared-target
        // dir is live.
        let _ = fs::write(
            format!("{job_dir}/state.json"),
            b"{\"units\":[{\"id\":\"u1\",\"status\":\"pending\"}]}",
        );
        let inc = format!("{factory_root}/shared-target/j1/debug/incremental");
        let asm = format!("{job_dir}/assembly/target");
        let _ = fs::create_dir_all(&inc);
        let _ = fs::create_dir_all(&asm);
        let _ = fs::write(format!("{inc}/seed.bin"), vec![b'x'; 1024]);
        let _ = fs::write(format!("{asm}/seed.bin"), vec![b'y'; 2048]);
        // Both dirs are freshly created (< 300s old), which the
        // selection marks live by mtime — age the assembly dir so
        // the gate decision, not the mtime rule, is under test.
        let touched = std::process::Command::new("touch")
            .args(["-d", "1 hour ago", &asm])
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        assert!(touched, "touch -d must age the assembly dir");
        let cfg = Config {
            jobs_dir: jobs_dir.clone(),
            factory_root: factory_root.clone(),
            state_dir: state_dir.clone(),
            outbox_path: format!("{root}/outbox.jsonl"),
            ledger_py: format!("{root}/ledger.py"),
            ..Config::default()
        };
        let mut ctx = Ctx {
            cfg: &cfg,
            key: None,
            armed: false,
            counters: Counters::default(),
            counters_dirty: false,
        };
        let (freed, skipped) =
            free_targets(&mut ctx, "j1", &job_dir, 500_000_000).expect("free_targets");
        assert_eq!(freed, 2048, "assembly/target seed must be freed");
        assert_eq!(skipped.len(), 1, "one candidate skipped: {skipped:?}");
        assert!(
            skipped[0].0.ends_with("debug/incremental"),
            "skipped path must be the incremental dir: {:?}",
            skipped[0]
        );
        assert!(
            skipped[0].1.contains("live"),
            "skip reason must name liveness: {:?}",
            skipped[0]
        );
        assert!(
            std::path::Path::new(&inc).exists(),
            "live incremental dir must survive"
        );
        assert!(
            !std::path::Path::new(&asm).exists(),
            "assembly/target must be freed"
        );
        let _ = fs::remove_dir_all(&root);
    }

    fn kill_stub_group(pid: i64) {
        // Detached stubs are their own process-group leaders
        // (u8::launch_detached sets process_group(0)), so a
        // negative-pid kill takes the sh AND its sleep child.
        // Best-effort: the stub exits on its own after 30s.
        unsafe {
            libc::kill(-(pid as i32), libc::SIGTERM);
        }
    }

    fn redispatch_fixture(name: &str, status: &str) -> (String, String, Config) {
        let root = fixture_root(name);
        let _ = fs::create_dir_all(&root);
        // Absolute paths: the relaunch resolves + spawns the
        // scheduler stub from another cwd (same Lane B lesson as
        // the D-1 test above).
        let root = fs::canonicalize(&root)
            .unwrap()
            .to_string_lossy()
            .into_owned();
        let factory_root = format!("{root}/factory");
        let jobs_dir = format!("{factory_root}/jobs");
        let job_dir = format!("{jobs_dir}/j1");
        let state_dir = format!("{root}/state");
        let _ = fs::create_dir_all(&job_dir);
        let _ = fs::create_dir_all(&state_dir);
        let _ = fs::write(
            format!("{job_dir}/state.json"),
            format!("{{\"units\":[{{\"id\":\"u1\",\"status\":\"{status}\"}}]}}"),
        );
        let _ = fs::write(format!("{job_dir}/workorder.txt"), b"test workorder");
        // Stub scheduler: the basename MUST be organelle-factory
        // (u8::launch_detached is scheduler-only) and it must
        // stay alive past the pid_alive check, so it sleeps.
        let stub = format!("{root}/organelle-factory");
        let _ = fs::write(&stub, "#!/bin/sh\nsleep 30\n");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&stub, fs::Permissions::from_mode(0o755));
        }
        let cfg = Config {
            jobs_dir: jobs_dir.clone(),
            factory_root: factory_root.clone(),
            scheduler_binary: stub,
            // u3::liveness canonicalizes both binaries; /bin/true
            // exists and matches no running process.
            worker_binary: "/bin/true".to_string(),
            state_dir: state_dir.clone(),
            outbox_path: format!("{root}/outbox.jsonl"),
            ledger_py: format!("{root}/ledger.py"),
            parallel: 1,
            unit_timeout_secs: 60,
            ..Config::default()
        };
        (root, job_dir, cfg)
    }

    fn redispatch_action() -> u5::RepairAction {
        u5::RepairAction {
            kind: u5::ActionKind::Redispatch,
            job: "j1".to_string(),
            unit: Some("u1".to_string()),
            reason: "test".to_string(),
            evidence: vec![],
            params: serde_json::Value::Null,
        }
    }

    #[test]
    fn redispatch_pending_skips_reset_and_relaunches() {
        // D-3 regression: the planner emits [ResetUnit,
        // Redispatch], so by the time Redispatch runs the unit is
        // already pending — the reset must be SKIPPED (a blind
        // re-reset hits reset_unit's SPEC §5.5 race guard with
        // NotFailed and the relaunch never runs) and the relaunch
        // must still run.
        let (root, job_dir, cfg) = redispatch_fixture("redispatch_pending", "pending");
        let mut ctx = Ctx {
            cfg: &cfg,
            key: None,
            armed: false,
            counters: Counters::default(),
            counters_dirty: false,
        };
        let snap = u1::snapshot(&job_dir).expect("snapshot");
        let mut target_override = None;
        let msg = execute_action(
            &mut ctx,
            "j1",
            &job_dir,
            &redispatch_action(),
            &mut target_override,
            &snap,
            false,
        )
        .expect("redispatch on pending must succeed");
        assert!(
            msg.contains("reset already done"),
            "message must name the skipped reset: {msg}"
        );
        assert!(
            msg.contains("relaunch: detached scheduler pid"),
            "relaunch must run on the pending path: {msg}"
        );
        let jc = ctx.counters.jobs.get("j1").expect("job counters");
        assert!(
            !jc.repairs.iter().any(|r| r.kind == "reset-unit"),
            "no reset-unit repair mark: the reset really did not run"
        );
        assert_eq!(jc.redispatches, vec!["u1".to_string()]);
        let pid = jc.scheduler_launch_pid.expect("scheduler pid recorded");
        let snap2 = u1::snapshot(&job_dir).expect("re-snapshot");
        assert_eq!(snap2.units[0].status, u1::UnitStatus::Pending);
        kill_stub_group(pid);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn redispatch_failed_resets_then_relaunches() {
        // D-3 regression, other branch: a standalone Redispatch
        // on a FAILED unit resets first (the unit IS failed, so
        // the §5.5 race guard accepts it) and then relaunches.
        let (root, job_dir, cfg) = redispatch_fixture("redispatch_failed", "failed");
        let mut ctx = Ctx {
            cfg: &cfg,
            key: None,
            armed: false,
            counters: Counters::default(),
            counters_dirty: false,
        };
        let snap = u1::snapshot(&job_dir).expect("snapshot");
        let mut target_override = None;
        let msg = execute_action(
            &mut ctx,
            "j1",
            &job_dir,
            &redispatch_action(),
            &mut target_override,
            &snap,
            false,
        )
        .expect("redispatch on failed must succeed");
        assert!(
            msg.contains("failed -> pending"),
            "the reset must run first on the failed path: {msg}"
        );
        assert!(
            msg.contains("relaunch: detached scheduler pid"),
            "relaunch must run after the reset: {msg}"
        );
        let jc = ctx.counters.jobs.get("j1").expect("job counters");
        assert!(
            jc.repairs.iter().any(|r| r.kind == "reset-unit"),
            "a reset-unit repair mark must exist on the failed path"
        );
        assert_eq!(jc.redispatches, vec!["u1".to_string()]);
        let pid = jc.scheduler_launch_pid.expect("scheduler pid recorded");
        let snap2 = u1::snapshot(&job_dir).expect("re-snapshot");
        assert_eq!(snap2.units[0].status, u1::UnitStatus::Pending);
        kill_stub_group(pid);
        let _ = fs::remove_dir_all(&root);
    }

    // Tier 1 runs a real `cargo test` in the fixture worktree;
    // serialize the two VerifyReceipt tests so only one rustc
    // runs at a time (box RAM is tight — a second concurrent
    // compile could push available RAM under the 1GB SPEC §10
    // skip threshold and flip the shape-only case substantive).
    static TIER1_MUTEX: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn verify_receipt_fixture(
        name: &str,
        test_passes: bool,
    ) -> (String, String, String, String, Config) {
        let root = fixture_root(name);
        let _ = fs::create_dir_all(&root);
        // Absolute paths: Tier 1 runs cargo with cwd=worktree
        // and a CARGO_TARGET_DIR under the factory root — both
        // must resolve the same way from any cwd.
        let root = fs::canonicalize(&root)
            .unwrap()
            .to_string_lossy()
            .into_owned();
        let factory_root = format!("{root}/factory");
        let jobs_dir = format!("{factory_root}/jobs");
        let job_dir = format!("{jobs_dir}/j1");
        let state_dir = format!("{root}/state");
        let worktree = format!("{factory_root}/worktrees/j1-u1");
        let _ = fs::create_dir_all(format!("{job_dir}/receipts/units"));
        let _ = fs::create_dir_all(&state_dir);
        let _ = fs::create_dir_all(format!("{worktree}/src"));
        let _ = fs::write(
            format!("{job_dir}/state.json"),
            b"{\"units\":[{\"id\":\"u1\",\"status\":\"done\"}]}",
        );
        // Receipt claims the test passed; the worktree test
        // decides whether Tier 1 agrees.
        let receipt_path = format!("{job_dir}/receipts/units/u1.receipt.json");
        let _ = fs::write(
            &receipt_path,
            "{\"unit_id\":\"u1\",\"provider\":\"test\",\"valence\":\"Positive\",\"test_pass\":true}",
        );
        let _ = fs::write(
            format!("{worktree}/Cargo.toml"),
            "[package]\nname = \"wt\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        );
        let body = if test_passes {
            "assert!(1 + 1 == 2);"
        } else {
            "panic!(\"fixture test fails on purpose\");"
        };
        let _ = fs::write(
            format!("{worktree}/src/lib.rs"),
            format!("#[test]\nfn fixture_unit_test() {{\n    {body}\n}}\n"),
        );
        let cfg = Config {
            // u6::wrap rejects an empty actor (EmptyActor) and
            // seal_and_ledger swallows the seal failure — without
            // this, the seal silently never lands.
            actor: ACTOR.to_string(),
            jobs_dir: jobs_dir.clone(),
            factory_root: factory_root.clone(),
            state_dir: state_dir.clone(),
            outbox_path: format!("{root}/outbox.jsonl"),
            ledger_py: format!("{root}/ledger.py"),
            ..Config::default()
        };
        (root, job_dir, state_dir, receipt_path, cfg)
    }

    fn verify_receipt_action() -> u5::RepairAction {
        u5::RepairAction {
            kind: u5::ActionKind::VerifyReceipt,
            job: "j1".to_string(),
            unit: Some("u1".to_string()),
            reason: "test".to_string(),
            evidence: vec![],
            params: serde_json::Value::Null,
        }
    }

    fn sealed_verify_payload(state_dir: &str) -> serde_json::Value {
        let log = fs::read_to_string(format!("{state_dir}/receipts.jsonl"))
            .expect("receipts.jsonl must exist (sealed, not stdout-only)");
        let last = log.lines().last().expect("one sealed envelope");
        let env: serde_json::Value =
            serde_json::from_str(last).expect("envelope is valid JSON");
        assert_eq!(
            env["payload"]["action"], "verify-receipt",
            "sealed payload must be the verify-receipt outcome"
        );
        env["payload"].clone()
    }

    #[test]
    fn verify_receipt_substantive_marks_failed_and_records_reject() {
        // D-4 arm-level regression: the receipt claims
        // test_pass but the Tier-1 re-run FAILS -> substantive
        // reject -> the unit must NOT stay done: marked failed,
        // reject recorded durably (receipt sha + verbatim
        // reasons), and the outcome sealed (not stdout-only).
        // Tier 2 has no verifier binary here, so it reports
        // ERROR (Tier 1 stands) — the substantive call comes
        // from Tier 1 alone.
        // Poison-resistant: if the sibling test panicked while
        // holding the lock, still run (a cascade skip would hide
        // a real result).
        let _guard = TIER1_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let (root, job_dir, state_dir, receipt_path, cfg) =
            verify_receipt_fixture("verify_substantive", false);
        let key = b"test-key-32-bytes-long-for-hs256!!";
        let mut ctx = Ctx {
            cfg: &cfg,
            key: Some(key.to_vec()),
            armed: false,
            counters: Counters::default(),
            counters_dirty: false,
        };
        let snap = u1::snapshot(&job_dir).expect("snapshot");
        let mut target_override = None;
        let msg = execute_action(
            &mut ctx,
            "j1",
            &job_dir,
            &verify_receipt_action(),
            &mut target_override,
            &snap,
            false,
        )
        .expect("verify-receipt arm must succeed");
        assert!(
            msg.contains("substantive reject"),
            "message must name the substantive reject: {msg}"
        );
        // Unit un-done.
        let snap2 = u1::snapshot(&job_dir).expect("re-snapshot");
        assert_eq!(snap2.units[0].status, u1::UnitStatus::Failed);
        // Durable reject record with the receipt sha.
        let jc = ctx.counters.jobs.get("j1").expect("job counters");
        let rej = jc.verify_rejects.get("u1").expect("reject recorded");
        let receipt_bytes = fs::read(&receipt_path).expect("receipt bytes");
        assert_eq!(rej.receipt_sha, u6::sha256_hex(&receipt_bytes));
        assert!(
            rej.reasons.contains("tier1_detail"),
            "reasons must carry the tier-1 detail verbatim: {}",
            rej.reasons
        );
        assert!(ctx.counters_dirty, "counters must be dirty (reject persists)");
        // Sealed, not stdout-only.
        let payload = sealed_verify_payload(&state_dir);
        assert_eq!(payload["substantive"], true);
        assert_eq!(payload["marked_failed"], true);
        assert_eq!(payload["unit"], "u1");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn verify_receipt_shape_only_leaves_unit_done() {
        // D-4 arm-level regression, other branch: the Tier-1
        // re-run AGREES with the receipt and Tier 2 is
        // non-substantive (no verifier here -> ERROR, Tier 1
        // stands) -> NOT substantive: the unit stays done, no
        // reject is recorded, but the outcome is still sealed.
        // Poison-resistant: if the sibling test panicked while
        // holding the lock, still run (a cascade skip would hide
        // a real result).
        let _guard = TIER1_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let (root, job_dir, state_dir, _receipt_path, cfg) =
            verify_receipt_fixture("verify_shape_only", true);
        let key = b"test-key-32-bytes-long-for-hs256!!";
        let mut ctx = Ctx {
            cfg: &cfg,
            key: Some(key.to_vec()),
            armed: false,
            counters: Counters::default(),
            counters_dirty: false,
        };
        let snap = u1::snapshot(&job_dir).expect("snapshot");
        let mut target_override = None;
        let msg = execute_action(
            &mut ctx,
            "j1",
            &job_dir,
            &verify_receipt_action(),
            &mut target_override,
            &snap,
            false,
        )
        .expect("verify-receipt arm must succeed");
        assert!(
            !msg.contains("substantive reject"),
            "shape-only must not be a substantive reject: {msg}"
        );
        let snap2 = u1::snapshot(&job_dir).expect("re-snapshot");
        assert_eq!(snap2.units[0].status, u1::UnitStatus::Done);
        let jc = ctx.counters.jobs.get("j1").expect("job counters");
        assert!(
            jc.verify_rejects.is_empty(),
            "no reject on the shape-only path"
        );
        let payload = sealed_verify_payload(&state_dir);
        assert_eq!(payload["substantive"], false);
        assert_eq!(payload["marked_failed"], false);
        let _ = fs::remove_dir_all(&root);
    }

    fn reconcile_fixture(name: &str) -> (String, String, Config, String) {
        // u1 failed + receipt claiming pass; u2 running + receipt
        // claiming pass. Callers add a LIVE verify_reject record
        // (sha == the returned receipt sha) when they need one.
        let root = fixture_root(name);
        let _ = fs::create_dir_all(&root);
        let root = fs::canonicalize(&root)
            .unwrap()
            .to_string_lossy()
            .into_owned();
        let factory_root = format!("{root}/factory");
        let jobs_dir = format!("{factory_root}/jobs");
        let job_dir = format!("{jobs_dir}/j1");
        let state_dir = format!("{root}/state");
        let _ = fs::create_dir_all(format!("{job_dir}/receipts/units"));
        let _ = fs::create_dir_all(&state_dir);
        let _ = fs::write(
            format!("{job_dir}/state.json"),
            b"{\"units\":[{\"id\":\"u1\",\"status\":\"failed\"},{\"id\":\"u2\",\"status\":\"running\"}]}",
        );
        let receipt_path = format!("{job_dir}/receipts/units/u1.receipt.json");
        let receipt_bytes =
            b"{\"unit_id\":\"u1\",\"provider\":\"test\",\"valence\":\"Positive\",\"test_pass\":true}";
        let _ = fs::write(&receipt_path, receipt_bytes);
        let _ = fs::write(
            format!("{job_dir}/receipts/units/u2.receipt.json"),
            b"{\"unit_id\":\"u2\",\"provider\":\"test\",\"valence\":\"Positive\",\"test_pass\":true}",
        );
        let receipt_sha = u6::sha256_hex(receipt_bytes);
        // Dummy scheduler binary: exists on disk (liveness
        // canonicalizes it) but no process runs it, so the
        // reconcile arm sees a dead scheduler.
        let stub = format!("{root}/organelle-factory");
        let _ = fs::write(&stub, "#!/bin/sh\nsleep 30\n");
        let cfg = Config {
            actor: ACTOR.to_string(),
            jobs_dir: jobs_dir.clone(),
            factory_root: factory_root.clone(),
            scheduler_binary: stub,
            worker_binary: "/bin/true".to_string(),
            state_dir: state_dir.clone(),
            outbox_path: format!("{root}/outbox.jsonl"),
            ledger_py: format!("{root}/ledger.py"),
            ..Config::default()
        };
        (root, job_dir, cfg, receipt_sha)
    }

    fn reconcile_action() -> u5::RepairAction {
        u5::RepairAction {
            kind: u5::ActionKind::Reconcile,
            job: "j1".to_string(),
            unit: None,
            reason: "test".to_string(),
            evidence: vec![],
            params: serde_json::Value::Null,
        }
    }

    #[test]
    fn reconcile_skips_live_verify_reject() {
        // D-5 REGRESSION (interceptor 2): pre-fix, Reconcile
        // flipped a rejected unit failed->done ("receipts
        // authoritative"), silently reverting the reject and
        // leaving a stale record. A unit with a LIVE reject
        // must stay failed; unrelated units still reconcile.
        let (root, job_dir, cfg, receipt_sha) =
            reconcile_fixture("reconcile_skip_reject");
        let mut counters = Counters::default();
        counters
            .jobs
            .entry("j1".to_string())
            .or_default()
            .verify_rejects
            .insert(
                "u1".to_string(),
                VerifyReject {
                    receipt_sha,
                    reasons: "SIGNATURE_INVALID".to_string(),
                    ts: 999,
                },
            );
        let mut ctx = Ctx {
            cfg: &cfg,
            key: None,
            armed: false,
            counters,
            counters_dirty: false,
        };
        let snap = u1::snapshot(&job_dir).expect("snapshot");
        let mut target_override = None;
        let msg = execute_action(
            &mut ctx,
            "j1",
            &job_dir,
            &reconcile_action(),
            &mut target_override,
            &snap,
            false,
        )
        .expect("reconcile must succeed");
        assert!(
            msg.contains("skipped verify_reject") && msg.contains("u1"),
            "reconcile must name the skipped rejected unit: {msg}"
        );
        let snap2 = u1::snapshot(&job_dir).expect("re-snapshot");
        let u1b = snap2.units.iter().find(|u| u.id == "u1").unwrap();
        let u2b = snap2.units.iter().find(|u| u.id == "u2").unwrap();
        assert_eq!(
            u1b.status,
            u1::UnitStatus::Failed,
            "D-5: a live-reject unit must stay failed through reconcile"
        );
        assert_eq!(
            u2b.status,
            u1::UnitStatus::Done,
            "unrelated units still reconcile (running + passing receipt -> done)"
        );
        // The reject record survives reconcile (only the
        // ResetUnit that re-dispatches consumes it).
        let jc = ctx.counters.jobs.get("j1").expect("job counters");
        assert!(
            jc.verify_rejects.contains_key("u1"),
            "reconcile must not consume the reject record"
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn reconcile_reverts_failed_passing_receipt_without_reject() {
        // D-5 targeting guard (other side): with NO live reject
        // record, the pre-existing §5.1 behavior stands — a
        // failed unit whose receipt claims pass reconciles to
        // done. The skip is reject-scoped, not a rewrite of
        // reconcile.
        let (root, job_dir, cfg, _sha) = reconcile_fixture("reconcile_no_reject");
        let mut ctx = Ctx {
            cfg: &cfg,
            key: None,
            armed: false,
            counters: Counters::default(),
            counters_dirty: false,
        };
        let snap = u1::snapshot(&job_dir).expect("snapshot");
        let mut target_override = None;
        let msg = execute_action(
            &mut ctx,
            "j1",
            &job_dir,
            &reconcile_action(),
            &mut target_override,
            &snap,
            false,
        )
        .expect("reconcile must succeed");
        assert!(
            !msg.contains("skipped verify_reject"),
            "no skip without a live reject: {msg}"
        );
        let snap2 = u1::snapshot(&job_dir).expect("re-snapshot");
        let u1b = snap2.units.iter().find(|u| u.id == "u1").unwrap();
        assert_eq!(
            u1b.status,
            u1::UnitStatus::Done,
            "without a reject, failed + passing receipt still reconciles to done"
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn resolve_binary_absolute_and_path() {
        let via_path = resolve_binary("sh").expect("sh on PATH");
        assert!(via_path.starts_with('/'), "PATH resolution must be absolute");
        assert!(std::path::Path::new(&via_path).is_file());
        // /bin/sh is a symlink to dash: the absolute form and the
        // PATH form converge on the same canonical path.
        let via_abs = resolve_binary("/bin/sh").expect("/bin/sh resolves");
        assert_eq!(via_path, via_abs);
        // The file NAME is preserved, never canonicalized through:
        // ~/.cargo/bin/cargo is a symlink to rustup, and resolving
        // it to rustup makes the proxy run `rustup test` (D6
        // failure, 2026-11-20).
        let cargo = resolve_binary("cargo").expect("cargo on PATH");
        assert!(cargo.ends_with("/cargo"), "cargo resolves to {cargo}");
        assert!(resolve_binary("definitely-not-a-binary-xyz").is_err());
    }

    #[test]
    fn caller_rules_enforced() {
        let ok_py = vec!["python3".to_string(), "/x/ledger.py".to_string()];
        assert!(check_caller_rules(&ok_py).is_ok());
        let bad_py = vec!["python3".to_string(), "/x/foo.py".to_string()];
        assert!(check_caller_rules(&bad_py).is_err());
        let ok_git = vec![
            "git".to_string(),
            "-C".to_string(),
            "/x".to_string(),
            "rev-parse".to_string(),
            "HEAD".to_string(),
        ];
        assert!(check_caller_rules(&ok_git).is_ok());
        let bad_git = vec!["git".to_string(), "status".to_string()];
        assert!(check_caller_rules(&bad_git).is_err());
        assert!(check_caller_rules(&[]).is_err());
    }

    #[test]
    fn last_repair_ts_and_startup_counts() {
        let jc = JobCounters {
            repairs: vec![
                RepairMark {
                    ts: 100,
                    kind: "relaunch".to_string(),
                    unit: None,
                },
                RepairMark {
                    ts: 200,
                    kind: "relaunch-startup".to_string(),
                    unit: None,
                },
                RepairMark {
                    ts: 50,
                    kind: "reconcile".to_string(),
                    unit: None,
                },
            ],
            redispatches: vec![],
            kills: vec![],
            verify_rejects: HashMap::new(),
            scheduler_launched_ts: Some(900),
            scheduler_launch_pid: Some(123),
        };
        assert_eq!(last_repair_ts(&jc), Some(200));
        assert_eq!(count_startup_deaths_24h(&jc, 1000), 1);
        // Launched 100s ago and dead now: startup-phase death.
        assert!(startup_death(&jc, 1000, false));
        // Alive now: not a death at all.
        assert!(!startup_death(&jc, 1000, true));
        // Launched 900s ago: outside the startup window.
        assert!(!startup_death(&jc, 1900, false));
        let no_launch = JobCounters {
            scheduler_launched_ts: None,
            ..Default::default()
        };
        assert!(!startup_death(&no_launch, 1000, false));
    }

    #[test]
    fn chain_audit_torn_tail_truncates() {
        // WO-CR-08: a partial last line is truncated WITH A
        // RECORD and the chain continues from the last good seal.
        let root = fixture_root("audit_torn");
        let _ = fs::create_dir_all(&root);
        let cfg = Config {
            state_dir: root.clone(),
            ..Config::default()
        };
        let key = b"test-key-32-bytes-long-for-hs256!!";
        let env = u6::wrap(
            "factory-remediator",
            "claim-1",
            "established",
            &serde_json::json!({"x": 1}),
            "GENESIS",
            "2026-11-20T00:00:00Z",
            key,
        )
        .expect("wrap");
        let good = serde_json::to_string(&env).unwrap();
        let _ = fs::write(
            format!("{root}/receipts.jsonl"),
            format!("{good}\n{{\"actor\":\"factory-remed"),
        );
        let audit = audit_chain(&cfg, Some(key));
        assert_eq!(audit.status, "torn-tail-truncated");
        assert!(audit.sealed_ok);
        let after = fs::read_to_string(format!("{root}/receipts.jsonl")).unwrap();
        assert_eq!(after.trim(), good);
        assert_eq!(chain_head(&format!("{root}/receipts.jsonl")), env.seal);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn chain_audit_missing_non_first_run() {
        // WO-CR-08: a missing log with prior state is UNKNOWN,
        // never a silent GENESIS.
        let root = fixture_root("audit_missing");
        let _ = fs::create_dir_all(&root);
        let _ = fs::write(format!("{root}/repairs.json"), b"{\"jobs\":{}}");
        let cfg = Config {
            state_dir: root.clone(),
            ..Config::default()
        };
        let audit = audit_chain(&cfg, None);
        assert_eq!(audit.status, "missing-non-first-run");
        assert!(!audit.sealed_ok);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn chain_audit_missing_with_spool_recovers() {
        // WO-CR-08: a missing log WITH spooled envelopes is
        // recovery (the drain re-seals onto GENESIS), not loss —
        // and a bare remediator.log is NOT evidence of a chain
        // (every invocation writes it, including runs that never
        // sealed anything).
        let root = fixture_root("audit_spool");
        let _ = fs::create_dir_all(format!("{root}/spool"));
        let _ = fs::write(format!("{root}/remediator.log"), b"audit line\n");
        let _ = fs::write(format!("{root}/spool/abc.json"), b"{}");
        let cfg = Config {
            state_dir: root.clone(),
            ..Config::default()
        };
        let audit = audit_chain(&cfg, None);
        assert_eq!(audit.status, "missing-spool-recovery");
        assert!(audit.sealed_ok);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn spool_drain_reseals_and_appends() {
        // WO-CR-08: a spooled envelope is re-sealed against the
        // current head (payload unchanged) and appended.
        let root = fixture_root("spool_drain");
        let _ = fs::create_dir_all(format!("{root}/spool"));
        let cfg = Config {
            state_dir: root.clone(),
            ..Config::default()
        };
        let key = b"test-key-32-bytes-long-for-hs256!!";
        let env = u6::wrap(
            "factory-remediator",
            "claim-spool",
            "established",
            &serde_json::json!({"job": "j1"}),
            "GENESIS",
            "2026-11-20T00:00:00Z",
            key,
        )
        .expect("wrap");
        let line = serde_json::to_string(&env).unwrap();
        let _ = fs::write(format!("{root}/spool/claim-spool.json"), &line);
        let (drained, left) = drain_spool(&cfg, key);
        assert_eq!(drained, 1);
        assert!(left.is_empty());
        assert!(!std::path::Path::new(&format!("{root}/spool/claim-spool.json")).exists());
        let log = fs::read_to_string(format!("{root}/receipts.jsonl")).unwrap();
        let drained_env: u6::Envelope = serde_json::from_str(log.trim()).unwrap();
        assert_eq!(drained_env.claim_id, "claim-spool");
        assert_eq!(drained_env.payload, serde_json::json!({"job": "j1"}));
        assert!(u6::verify_chain(&[drained_env], key).is_ok());
        let _ = fs::remove_dir_all(&root);
    }
}
