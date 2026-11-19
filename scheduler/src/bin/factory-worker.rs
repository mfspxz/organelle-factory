//! factory-worker: headless factory worker binary (Rust port).
//!
//! Usage:
//!     factory-worker --assignment assignment.json --out receipt.json
//!
//! Exit codes: 0 = valence Positive, 1 = valence Negative, 2 = worker
//! error (unusable assignment; no receipt written). Same contract as the
//! Python `workers/worker.py` this binary replaces.
//!
//! Worktree subcommands (used by the scheduler's `create_worktree` step 1):
//!     factory-worker worktree create <path>
//!     factory-worker worktree destroy [--keep] <path>

use organelle_factory::worker::worktree::{self, WorktreeRoot};
use organelle_factory::worker::{load_assignment, receipt_json, run_assignment};
use std::path::PathBuf;
use std::process::ExitCode;

fn print_usage() {
    eprintln!(
        "usage: factory-worker --assignment <assignment.json> --out <receipt.json>\n\
         factory-worker worktree create <path>\n\
         factory-worker worktree destroy [--keep] <path>"
    );
}

fn run_worker(argv: &[String]) -> u8 {
    let mut assignment: Option<PathBuf> = None;
    let mut out: Option<PathBuf> = None;
    let mut i = 1;
    while i < argv.len() {
        match argv[i].as_str() {
            "--assignment" => {
                i += 1;
                match argv.get(i) {
                    Some(v) => assignment = Some(PathBuf::from(v)),
                    None => {
                        eprintln!("factory-worker: error: --assignment needs a file");
                        print_usage();
                        return 2;
                    }
                }
            }
            "--out" => {
                i += 1;
                match argv.get(i) {
                    Some(v) => out = Some(PathBuf::from(v)),
                    None => {
                        eprintln!("factory-worker: error: --out needs a file");
                        print_usage();
                        return 2;
                    }
                }
            }
            "--help" | "-h" => {
                print_usage();
                return 0;
            }
            other => {
                eprintln!("factory-worker: error: unknown argument: {other}");
                print_usage();
                return 2;
            }
        }
        i += 1;
    }
    let (Some(assignment), Some(out)) = (assignment, out) else {
        eprintln!("factory-worker: error: --assignment and --out are both required");
        print_usage();
        return 2;
    };

    let assignment = match load_assignment(&assignment) {
        Ok(a) => a,
        Err(e) => {
            eprintln!("worker: bad assignment: {e}");
            return 2;
        }
    };

    let receipt = run_assignment(&assignment);
    if let Err(e) = std::fs::write(&out, receipt_json(&receipt)) {
        eprintln!("worker: cannot write receipt: {e}");
        return 2;
    }
    if receipt
        .get("valence")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        == "Positive"
    {
        0
    } else {
        1
    }
}

fn run_worktree(argv: &[String]) -> u8 {
    // argv: [factory-worker, worktree, create|destroy, ...]
    let Some(op) = argv.get(2).map(|s| s.as_str()) else {
        eprintln!("factory-worker: error: worktree needs a subcommand (create|destroy)");
        print_usage();
        return 2;
    };
    let roots = match WorktreeRoot::detect() {
        Ok(r) => r,
        Err(e) => {
            eprintln!("factory-worker: error: {e}");
            return 1;
        }
    };
    match op {
        "create" => {
            let Some(path) = argv.get(3) else {
                eprintln!("factory-worker: error: worktree create needs a path");
                return 2;
            };
            let path = PathBuf::from(path);
            // The scheduler passes a full path directly under the
            // worktrees root; the unit id is its file name.
            let Some(unit_id) = path.file_name().map(|n| n.to_string_lossy().into_owned())
            else {
                eprintln!("factory-worker: error: worktree create needs a path with a file name");
                return 2;
            };
            // Refuse paths that are not directly under the sandbox root.
            let parent = path.parent().map(|p| worktree::realpath_lexical(p));
            let sandbox = worktree::realpath_lexical(&roots.worktrees_root);
            if parent.as_ref() != Some(&sandbox) {
                eprintln!(
                    "factory-worker: error: worktree path must be directly under {}",
                    sandbox.display()
                );
                return 2;
            }
            match worktree::create(&roots, &unit_id) {
                Ok(created) => {
                    println!("{}", created.display());
                    0
                }
                Err(e) => {
                    eprintln!("factory-worker: error: {e}");
                    1
                }
            }
        }
        "destroy" => {
            let mut keep = false;
            let mut path: Option<String> = None;
            for arg in &argv[3..] {
                if arg == "--keep" {
                    keep = true;
                } else if path.is_none() {
                    path = Some(arg.clone());
                } else {
                    eprintln!("factory-worker: error: unexpected argument: {arg}");
                    return 2;
                }
            }
            let Some(path) = path else {
                eprintln!("factory-worker: error: worktree destroy needs a path");
                return 2;
            };
            match worktree::destroy(&roots, std::path::Path::new(&path), keep) {
                Ok(status) => {
                    println!(
                        "{}",
                        serde_json::to_string(&status).unwrap_or_else(|_| "{}".to_string())
                    );
                    0
                }
                Err(e) => {
                    eprintln!("factory-worker: error: {e}");
                    1
                }
            }
        }
        other => {
            eprintln!("factory-worker: error: unknown worktree subcommand: {other}");
            print_usage();
            2
        }
    }
}

fn main() -> ExitCode {
    let argv: Vec<String> = std::env::args().collect();
    let code = if argv.get(1).map(|s| s.as_str()) == Some("worktree") {
        run_worktree(&argv)
    } else {
        run_worker(&argv)
    };
    ExitCode::from(code)
}
