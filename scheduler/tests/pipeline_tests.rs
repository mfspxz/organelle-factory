//! Integration tests for the organelle-factory pipeline.
//!
//! These exercise the public API end to end across module boundaries:
//! parser (goals/rules/types/wiring) → partitioner determinism →
//! state transitions → queue FIFO order.

use organelle_core::TypeRef;
use organelle_factory::parser::parse;
use organelle_factory::partition::partition;
use organelle_factory::state::{FactoryState, UnitStatus};

const WORK_ORDER: &str = r#"
Word-count pipeline
RULES:
- Keep functions pure and total.
- Every unit must include unit tests.
TYPES:
1: struct=WordCounter; in=%global:Text; out=%global:WordCount
2: struct=WordReport; in=%global:WordCount; out=%domain:Report
3: in=%domain:Report; out=%client:Summary
WIRING:
1.0 -> 2.0
2.0 -> 3.0
1. Count the words in the input text
2. Render a short report from the word count
3. Personalize the report for the client
"#;

#[test]
fn parser_goals_rules_types_wiring() {
    let wo = parse(WORK_ORDER).unwrap();

    assert_eq!(wo.title, "Word-count pipeline");

    // goals
    assert_eq!(wo.goals.len(), 3);
    assert_eq!(wo.goals[0].n, 1);
    assert_eq!(wo.goals[2].text, "Personalize the report for the client");

    // rules
    assert_eq!(wo.rules.len(), 2);
    assert!(wo.rules[0].contains("pure"));

    // types
    let t1 = wo.types.get(&1).unwrap();
    assert_eq!(t1.struct_name.as_deref(), Some("WordCounter"));
    assert_eq!(t1.inputs, vec![TypeRef::global("Text")]);
    assert_eq!(t1.outputs, vec![TypeRef::global("WordCount")]);
    let t3 = wo.types.get(&3).unwrap();
    assert!(t3.struct_name.is_none()); // derived later
    assert_eq!(t3.outputs, vec![TypeRef::client("Summary")]);

    // wiring
    assert_eq!(wo.wiring.len(), 2);
    assert_eq!(wo.wiring[0].from_goal, 1);
    assert_eq!(wo.wiring[0].to_goal, 2);
    assert_eq!(wo.wiring[1].from_goal, 2);
    assert_eq!(wo.wiring[1].to_goal, 3);
}

#[test]
fn partitioner_is_deterministic() {
    // Same bytes in → identical units out, twice, including JSON form.
    let units_a = partition(&parse(WORK_ORDER).unwrap()).unwrap();
    let units_b = partition(&parse(WORK_ORDER).unwrap()).unwrap();

    assert_eq!(units_a.len(), 3);
    assert_eq!(units_a, units_b);
    assert_eq!(
        serde_json::to_string(&units_a).unwrap(),
        serde_json::to_string(&units_b).unwrap()
    );

    // ids are u{n}, struct names explicit or derived
    assert_eq!(units_a[0].id, "u1");
    assert_eq!(units_a[0].struct_name, "WordCounter");
    assert_eq!(units_a[2].id, "u3");
    assert!(!units_a[2].struct_name.is_empty());
    // order follows goal numbers
    let ns: Vec<u32> = units_a.iter().map(|u| u.goal_n).collect();
    assert_eq!(ns, vec![1, 2, 3]);
}

#[test]
fn state_transitions_persist() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("state.json");
    let ids = vec!["u1".to_string(), "u2".to_string()];

    let mut st = FactoryState::open(&path, &ids).unwrap();
    assert_eq!(st.get("u1").unwrap().status, UnitStatus::Pending);

    st.transition("u1", UnitStatus::Running).unwrap();
    st.set_worktree("u1", "/tmp/wt").unwrap();
    st.transition("u1", UnitStatus::Done).unwrap();
    st.set_receipt("u1", "/tmp/r.json").unwrap();
    st.transition("u2", UnitStatus::Failed).unwrap();

    // Reload from disk: full lifecycle survived.
    let st2 = FactoryState::load(&path).unwrap();
    let u1 = st2.get("u1").unwrap();
    assert_eq!(u1.status, UnitStatus::Done);
    assert_eq!(u1.worktree.as_deref(), Some("/tmp/wt"));
    assert_eq!(u1.receipt_path.as_deref(), Some("/tmp/r.json"));
    assert_eq!(st2.get("u2").unwrap().status, UnitStatus::Failed);
    assert!(st2.any_failed());
    assert!(!st2.all_done());
}

#[test]
fn queue_fifo_order() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("state.json");
    let ids: Vec<String> = (1..=4).map(|i| format!("u{i}")).collect();
    let mut st = FactoryState::open(&path, &ids).unwrap();

    // FIFO: insertion order.
    assert_eq!(st.pending_ids(10), ids);

    // Completed/running units are skipped, order of the rest preserved.
    st.transition("u1", UnitStatus::Done).unwrap();
    st.transition("u2", UnitStatus::Running).unwrap();
    assert_eq!(st.pending_ids(10), vec!["u3".to_string(), "u4".to_string()]);

    // Limit respected.
    assert_eq!(st.pending_ids(1), vec!["u3".to_string()]);

    // Resume: the reopening handle is a NEW holder. u2 was left
    // Running by the dropped handle — an orphaned lease (bug-hunt
    // wave 2: the old assertion here, pending == ["u4"], encoded
    // the wedge: a dead holder's Running unit stayed
    // un-dispatchable forever). open() re-queues the orphan, FIFO
    // order preserved, and names it in recovered_orphans().
    st.transition("u3", UnitStatus::Done).unwrap();
    let st2 = FactoryState::open(&path, &ids).unwrap();
    assert_eq!(st2.recovered_orphans(), vec!["u2".to_string()]);
    assert_eq!(
        st2.pending_ids(10),
        vec!["u2".to_string(), "u4".to_string()]
    );
}
