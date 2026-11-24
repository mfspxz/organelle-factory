//! organelle-factory: deterministic organelle factory scheduler.
//!
//! Usage:
//!   organelle-factory --work-order <file> [--parallel N] [--workdir <dir>]
//!
//! Progress lines go to stdout. Exit 0 iff every unit finished Done AND the
//! assembly's `cargo test` passed.

use organelle_factory::assemble::{assemble, AssembleConfig};
use organelle_factory::dispatch::{dispatch_round, DispatchConfig, UnitOutcome};
use organelle_factory::parser::parse;
use organelle_factory::partition::partition;
use organelle_factory::state::{FactoryState, UnitStatus};
use organelle_factory::FactoryError;
use std::path::PathBuf;

struct Args {
    work_order: PathBuf,
    parallel: usize,
    workdir: PathBuf,
    input_hash: Option<String>,
    timeout_secs: u64,
}

fn io(path: impl Into<String>, source: std::io::Error) -> String {
    format!("{}", FactoryError::Io { path: path.into(), source })
}

fn print_usage() {
    eprintln!("usage: organelle-factory --work-order <file> [--parallel N] [--workdir <dir>] [--input-hash <hex>] [--timeout SECS]");
}

/// Progress line to stdout, flushed immediately: the API server tails stdout
/// for SSE streaming, and block-buffered pipes would stall it.
fn progress(line: &str) {
    println!("{line}");
    let _ = std::io::Write::flush(&mut std::io::stdout());
}

fn parse_args(argv: &[String]) -> Result<Args, String> {
    let mut work_order: Option<PathBuf> = None;
    let mut parallel: usize = 1;
    let mut workdir: Option<PathBuf> = None;
    let mut input_hash: Option<String> = None;
    let mut timeout_secs: u64 = organelle_factory::dispatch::DEFAULT_UNIT_TIMEOUT_SECS;
    let mut i = 1;
    while i < argv.len() {
        match argv[i].as_str() {
            "--work-order" => {
                i += 1;
                work_order = Some(
                    argv.get(i)
                        .map(PathBuf::from)
                        .ok_or_else(|| "--work-order needs a file".to_string())?,
                );
            }
            "--parallel" => {
                i += 1;
                let n: usize = argv
                    .get(i)
                    .ok_or_else(|| "--parallel needs a number".to_string())?
                    .parse()
                    .map_err(|_| "--parallel needs a positive integer".to_string())?;
                if n == 0 {
                    return Err("--parallel must be at least 1".to_string());
                }
                parallel = n;
            }
            "--workdir" => {
                i += 1;
                workdir = Some(
                    argv.get(i)
                        .map(PathBuf::from)
                        .ok_or_else(|| "--workdir needs a directory".to_string())?,
                );
            }
            "--input-hash" => {
                i += 1;
                let h = argv
                    .get(i)
                    .ok_or_else(|| "--input-hash needs a hex string".to_string())?;
                if h.is_empty() || h.len() % 2 != 0 || !h.bytes().all(|b| b.is_ascii_hexdigit()) {
                    return Err("--input-hash must be even-length hex".to_string());
                }
                input_hash = Some(h.to_lowercase());
            }
            "--timeout" => {
                i += 1;
                let n: u64 = argv
                    .get(i)
                    .ok_or_else(|| "--timeout needs a number".to_string())?
                    .parse()
                    .map_err(|_| "--timeout needs a positive integer".to_string())?;
                if n == 0 {
                    return Err("--timeout must be at least 1".to_string());
                }
                timeout_secs = n;
            }
            "--help" | "-h" => {
                print_usage();
                std::process::exit(0);
            }
            other => return Err(format!("unknown argument: {other}")),
        }
        i += 1;
    }
    let work_order = work_order.ok_or_else(|| "--work-order <file> is required".to_string())?;
    let workdir = workdir.unwrap_or_else(|| PathBuf::from("."));
    Ok(Args {
        work_order,
        parallel,
        workdir,
        input_hash,
        timeout_secs,
    })
}

fn run() -> Result<i32, String> {
    let argv: Vec<String> = std::env::args().collect();
    let args = parse_args(&argv)?;

    // --- parse ---
    let text = std::fs::read_to_string(&args.work_order)
        .map_err(|e| format!("cannot read work order: {}", io(args.work_order.display().to_string(), e)))?;
    let order = parse(&text).map_err(|e| format!("{e}"))?;
    progress(&format!(
        "[parse] '{}': {} goal(s), {} rule(s), {} typed, {} wire(s)",
        order.title,
        order.goals.len(),
        order.rules.len(),
        order.types.len(),
        order.wiring.len()
    ));

    // --- partition ---
    let units = partition(&order).map_err(|e| format!("{e}"))?;
    for u in &units {
        progress(&format!(
            "[partition] {} goal {} '{}' -> struct {}",
            u.id, u.goal_n, u.goal_text, u.struct_name
        ));
    }

    // --- queue ---
    std::fs::create_dir_all(&args.workdir)
        .map_err(|e| format!("cannot create workdir: {}", io(args.workdir.display().to_string(), e)))?;
    // Idempotent: the API server also writes workorder.txt; never clobber.
    let workorder_path = args.workdir.join("workorder.txt");
    if !workorder_path.exists() {
        std::fs::write(&workorder_path, &text)
            .map_err(|e| format!("cannot write workorder.txt: {}", io(workorder_path.display().to_string(), e)))?;
    }
    let state_path = args.workdir.join("state.json");
    let mut state = FactoryState::open(
        &state_path,
        &units.iter().map(|u| u.id.clone()).collect::<Vec<_>>(),
    )
    .map_err(|e| format!("{e}"))?;
    progress(&format!(
        "[queue] {} unit(s) pending, {} done{}",
        state.pending_ids(usize::MAX).len(),
        state.units().iter().filter(|u| u.status == UnitStatus::Done).count(),
        if state.recovered_orphans().is_empty() {
            String::new()
        } else {
            format!(
                ", {} orphaned running unit(s) recovered: {}",
                state.recovered_orphans().len(),
                state.recovered_orphans().join(", ")
            )
        }
    ));

    // --- dispatch rounds ---
    let mut dispatch_cfg = DispatchConfig::new(args.workdir.clone());
    dispatch_cfg.parallel = args.parallel;
    dispatch_cfg.input_hash = args.input_hash.clone();
    dispatch_cfg.unit_timeout_secs = args.timeout_secs;
    let mut rounds = 0u32;
    loop {
        if !state.has_pending() {
            break;
        }
        rounds += 1;
        let outcomes: Vec<UnitOutcome> =
            dispatch_round(&dispatch_cfg, &mut state, &units, &order.rules)
                .map_err(|e| format!("{e}"))?;
        if outcomes.is_empty() {
            progress(&format!("[dispatch] round {rounds}: no progress (queue stalled)"));
            break;
        }
        for o in &outcomes {
            let st = match o.status {
                UnitStatus::Done => "done",
                UnitStatus::Failed => "FAILED",
                _ => "?",
            };
            progress(&format!("[dispatch] round {rounds}: {} {} ({})", o.unit_id, st, o.note));
        }
        if outcomes.iter().all(|o| o.status == UnitStatus::Failed) {
            progress(&format!("[dispatch] round {rounds}: every unit failed; stopping"));
            break;
        }
        if rounds > 10_000 {
            return Err("dispatch loop exceeded 10k rounds; aborting".to_string());
        }
    }

    if state.any_failed() {
        let failed: Vec<&str> = state
            .units()
            .iter()
            .filter(|u| u.status == UnitStatus::Failed)
            .map(|u| u.id.as_str())
            .collect();
        return Err(format!(
            "units failed: {}; assembly skipped",
            failed.join(", ")
        ));
    }
    if !state.all_done() {
        return Err("units still pending after dispatch; assembly skipped".to_string());
    }

    // --- assemble ---
    progress("[assemble] all units done; composing assembly/");
    let mut asm_cfg = AssembleConfig::new(args.workdir.clone());
    asm_cfg.input_hash = args.input_hash.clone();
    let receipt = assemble(&asm_cfg, &order, &units, &state).map_err(|e| format!("{e}"))?;
    progress(&format!(
        "[assemble] units=[{}] test_pass={} plan_hash={}",
        receipt.units.join(","),
        receipt.test_pass,
        receipt.plan_hash
    ));
    if !receipt.test_pass {
        progress(&format!("[assemble] test output tail:\n{}", receipt.test_output_tail));
        return Err("assembly cargo test failed".to_string());
    }

    progress(&format!(
        "[finish] OK: {} units assembled, tests pass, plan_hash={}",
        receipt.units.len(),
        receipt.plan_hash
    ));
    Ok(0)
}

fn main() {
    match run() {
        Ok(code) => std::process::exit(code),
        Err(e) => {
            // Distinguish usage errors (exit 2) from run failures (exit 1).
            let usage = e.starts_with("--") || e.starts_with("unknown argument");
            if usage {
                print_usage();
            }
            eprintln!("organelle-factory: error: {e}");
            std::process::exit(if usage { 2 } else { 1 });
        }
    }
}
