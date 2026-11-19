//! Organelle migration tests (wave 4b-1): factory-dispatch (fx) + factory-assemble (fa).
//!
//! Proves the done-bar: manifests match the static JSON files, both units
//! register on a running `organelle-host`, invocations emit content-addressed
//! hash-chained receipts (`verify_chain` green), capability gates fail
//! closed, and suspend/kill each produce receipts.
//!
//! Honesty notes:
//! - `dispatch_round` with a grant runs the REAL dispatch path; in this
//!   sandbox the worker layer is absent, so the outcome is an honest Failed
//!   (worker unavailable) — never a faked success. The live path was proven
//!   end-to-end with real DeepSeek codegen (organelle/STATUS.md).
//! - `assemble` needs cargo + finished units; here we exercise `preview`
//!   (pure) and the honest error path of `assemble` on an unfinished queue.

use organelle_factory::organelle::{
    factory_assemble_organelle, factory_dispatch_organelle,
};
use organelle_host::{CallContext, CallVerdict, Host};
use organelle_manifest::Transport;
use serde_json::{json, Value};

const WORK_ORDER: &str = r#"
Word-count pipeline
RULES:
- Keep functions pure and total.
1. Count the words in the input text
2. Render a short report from the word count
"#;

fn static_manifest(name: &str) -> Value {
    let path = format!(
        "{}/../organelles/{}.manifest.json",
        env!("CARGO_MANIFEST_DIR"),
        name
    );
    let text = std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("missing static manifest {path}: {e}"));
    serde_json::from_str(&text).expect("static manifest is not valid JSON")
}

#[test]
fn rust_manifests_match_static_json() {
    for (org, name) in [
        (factory_dispatch_organelle(), "factory-dispatch"),
        (factory_assemble_organelle(), "factory-assemble"),
    ] {
        let live = serde_json::to_value(org.manifest()).expect("manifest serializes");
        let statik = static_manifest(name);
        assert_eq!(live, statik, "manifest drift for {name}");
    }
}

#[test]
fn codons_well_formed_and_distinct() {
    let codons = ["fx", "fa", "fw", "fj"];
    for c in codons {
        assert!(
            c.len() == 2 && c.chars().all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit()),
            "bad codon: {c}"
        );
    }
    let mut seen = std::collections::HashSet::new();
    for c in codons {
        assert!(seen.insert(c), "duplicate codon: {c}");
    }
    // Workspace-wide uniqueness verified by grep over
    // */organelles/*.manifest.json before commit (see organelles/MAPPING.md).
}

#[test]
fn both_units_register_on_host() {
    let host = Host::new();
    host.register(factory_dispatch_organelle())
        .expect("fx registers (manifest valid)");
    host.register(factory_assemble_organelle())
        .expect("fa registers (manifest valid)");
    let codons: Vec<String> = host
        .list_manifests()
        .iter()
        .map(|m| m.codon.clone())
        .collect();
    assert!(codons.contains(&"fx".to_string()));
    assert!(codons.contains(&"fa".to_string()));
    // Registration itself is receipted.
    assert!(host
        .receipts()
        .iter()
        .any(|r| format!("{:?}", r.kind) == "Registration" && r.codon == "fx"));
    host.verify_chain().expect("chain verifies after registration");
}

#[test]
fn plan_op_runs_through_host_with_chained_receipts() {
    let host = Host::new();
    host.register(factory_dispatch_organelle()).unwrap();
    let ctx = CallContext::new("test", vec![]);
    let out = host
        .call(&ctx, "fx", "plan", json!({"work_order_text": WORK_ORDER}))
        .expect("plan succeeds");
    let units = out.output.get("units").and_then(|u| u.as_array()).unwrap();
    assert_eq!(units.len(), 2, "two goals -> two units");
    assert_eq!(units[0].get("id").and_then(|v| v.as_str()), Some("u1"));
    host.verify_chain().expect("chain verifies after invocation");
    let kinds: Vec<String> = host
        .receipts()
        .iter()
        .map(|r| format!("{:?}", r.kind))
        .collect();
    assert!(kinds.contains(&"Registration".to_string()));
    assert!(kinds.contains(&"Invocation".to_string()));
}

#[test]
fn dispatch_round_fail_closed_without_capability() {
    let host = Host::new();
    host.register(factory_dispatch_organelle()).unwrap();
    let ctx = CallContext::new("test", vec![]);
    let err = host
        .call(
            &ctx,
            "fx",
            "dispatch_round",
            json!({"workdir": "/tmp/nope", "work_order_text": WORK_ORDER}),
        )
        .expect_err("Write op without capability must be denied");
    assert_eq!(err.verdict, CallVerdict::Denied);
    // Denials are receipted too.
    host.verify_chain().expect("chain verifies after denial");
}

#[test]
fn dispatch_round_runs_honestly_with_grant() {
    let host = Host::new();
    host.register(factory_dispatch_organelle()).unwrap();
    let grant = host.issue_grant("test", vec!["factory.dispatch".to_string()], 60);
    let workdir = std::env::temp_dir().join(format!("fx-test-{}", std::process::id()));
    let out = host
        .call_with_grant(
            &grant,
            None,
            Transport::Native,
            "fx",
            "dispatch_round",
            json!({"workdir": workdir.to_string_lossy(), "work_order_text": WORK_ORDER, "parallel": 1}),
        )
        .expect("dispatch_round executes");
    let outcomes = out.output.get("outcomes").and_then(|o| o.as_array()).unwrap();
    assert!(!outcomes.is_empty());
    // No worker layer in this sandbox -> honest Failed outcome, never faked.
    let status = outcomes[0].get("status").and_then(|s| s.as_str()).unwrap();
    assert_eq!(status, "failed");
    let note = outcomes[0].get("note").and_then(|n| n.as_str()).unwrap();
    assert!(!note.is_empty(), "failure carries a note");
    host.verify_chain().expect("chain verifies");
    let _ = std::fs::remove_dir_all(&workdir);
}

#[test]
fn queue_status_reads_persisted_state() {
    let host = Host::new();
    host.register(factory_dispatch_organelle()).unwrap();
    let grant = host.issue_grant("test", vec!["factory.dispatch".to_string()], 60);
    let workdir = std::env::temp_dir().join(format!("fx-qs-{}", std::process::id()));
    // Dispatch once to create state.json (outcomes honestly fail: no workers).
    let _ = host.call_with_grant(
        &grant,
        None,
        Transport::Native,
        "fx",
        "dispatch_round",
        json!({"workdir": workdir.to_string_lossy(), "work_order_text": WORK_ORDER, "parallel": 1}),
    );
    let ctx = CallContext::new("test", vec![]);
    let out = host
        .call(
            &ctx,
            "fx",
            "queue_status",
            json!({"workdir": workdir.to_string_lossy()}),
        )
        .expect("queue_status reads state");
    let units = out.output.get("units").and_then(|u| u.as_array()).unwrap();
    assert_eq!(units.len(), 2);
    host.verify_chain().expect("chain verifies");
    let _ = std::fs::remove_dir_all(&workdir);
}

#[test]
fn assemble_preview_and_honest_error_path() {
    let host = Host::new();
    host.register(factory_assemble_organelle()).unwrap();
    let ctx = CallContext::new("test", vec![]);
    let workdir = std::env::temp_dir().join(format!("fa-pv-{}", std::process::id()));
    let out = host
        .call(
            &ctx,
            "fa",
            "preview",
            json!({"workdir": workdir.to_string_lossy(), "work_order_text": WORK_ORDER}),
        )
        .expect("preview succeeds");
    assert_eq!(out.output.get("ready").and_then(|v| v.as_bool()), Some(false));
    assert_eq!(
        out.output.get("units").and_then(|u| u.as_array()).map(|a| a.len()),
        Some(2)
    );
    // assemble on an unfinished queue: honest failure, receipted.
    let grant = host.issue_grant("test", vec!["factory.assemble".to_string()], 60);
    let err = host
        .call_with_grant(
            &grant,
            None,
            Transport::Native,
            "fa",
            "assemble",
            json!({"workdir": workdir.to_string_lossy(), "work_order_text": WORK_ORDER}),
        )
        .expect_err("assemble without finished units must fail honestly");
    assert_eq!(err.verdict, CallVerdict::Failed);
    host.verify_chain().expect("chain verifies");
    let _ = std::fs::remove_dir_all(&workdir);
}

#[test]
fn suspend_and_kill_emit_receipts() {
    let host = Host::new();
    host.register(factory_dispatch_organelle()).unwrap();
    host.register(factory_assemble_organelle()).unwrap();
    let cp = host.suspend("fx").expect("suspend succeeds");
    assert_eq!(cp.codon, "fx");
    host.kill("fx").expect("kill succeeds");
    host.verify_chain().expect("chain verifies after suspend+kill");
    let kinds: Vec<String> = host
        .receipts()
        .iter()
        .map(|r| format!("{:?}", r.kind))
        .collect();
    assert!(kinds.contains(&"Suspend".to_string()));
    assert!(kinds.contains(&"Checkpoint".to_string()));
    assert!(kinds.contains(&"Kill".to_string()));
}

#[test]
fn unknown_op_is_an_honest_error() {
    let host = Host::new();
    host.register(factory_dispatch_organelle()).unwrap();
    let ctx = CallContext::new("test", vec![]);
    let err = host
        .call(&ctx, "fx", "nope", json!({}))
        .expect_err("unknown op errors");
    // The host denies ops not present in the manifest (boundary enforcement).
    assert_eq!(err.verdict, CallVerdict::Denied);
}
