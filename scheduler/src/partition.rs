//! Partitioner: [`WorkOrder`] → one bounded [`WorkUnit`] per goal.
//!
//! Deterministic: same work order → byte-identical units, always.
//! No splitting heuristics, no LLM — one goal is one unit, with resource
//! ceilings that a worker may never exceed.

use crate::parser::WorkOrder;
use crate::{FactoryError, Result};
use organelle_core::TypeRef;
use serde::{Deserialize, Serialize};

/// Resource ceiling for a unit. Workers must stay inside it.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Constraints {
    pub max_files: u32,
    pub max_lines: u32,
}

impl Default for Constraints {
    fn default() -> Self {
        Self {
            max_files: 10,
            max_lines: 1000,
        }
    }
}

/// A bounded, typed work unit. This is what gets dispatched to a worker.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct WorkUnit {
    /// Deterministic id: `u{n}` where n is the goal number.
    pub id: String,
    pub goal_n: u32,
    pub goal_text: String,
    /// Rust struct name the worker must implement (from TYPES: or derived).
    pub struct_name: String,
    pub inputs: Vec<TypeRef>,
    pub outputs: Vec<TypeRef>,
    pub constraints: Constraints,
}

impl WorkUnit {
    /// The bounded prompt the worker receives. Fixed envelope: goal, types,
    /// constraints, rules. Nothing else — workers get no open-ended context.
    pub fn brief(&self, rules: &[String]) -> String {
        let mut b = format!(
            "UNIT {}\nGOAL {}: {}\nSTRUCT: {}\n",
            self.id, self.goal_n, self.goal_text, self.struct_name
        );
        let fmt_types = |ts: &[TypeRef]| {
            ts.iter()
                .map(|t| t.to_string())
                .collect::<Vec<_>>()
                .join(", ")
        };
        b.push_str(&format!("INPUTS: {}\n", fmt_types(&self.inputs)));
        b.push_str(&format!("OUTPUTS: {}\n", fmt_types(&self.outputs)));
        b.push_str(&format!(
            "CONSTRAINTS: at most {} files, at most {} lines of code total. Stay in scope: implement ONLY this goal.\n",
            self.constraints.max_files, self.constraints.max_lines
        ));
        b.push_str("DELIVERABLE: a single Rust source file named `<unit-id>.rs` implementing the struct above as `organelle_core::Organelle`, with unit tests. It must compile against organelle-core and its tests must pass under `cargo test`.\n");
        if !rules.is_empty() {
            b.push_str("RULES:\n");
            for r in rules {
                b.push_str(&format!("- {r}\n"));
            }
        }
        b
    }
}

/// Partition a work order into work units: exactly one unit per goal,
/// in ascending goal-number order.
pub fn partition(order: &WorkOrder) -> Result<Vec<WorkUnit>> {
    if order.goals.is_empty() {
        return Err(FactoryError::Partition("work order has no goals".into()));
    }
    let mut units = Vec::with_capacity(order.goals.len());
    for goal in &order.goals {
        let decl = order.types.get(&goal.n);
        let struct_name = match decl.and_then(|d| d.struct_name.clone()) {
            Some(name) => name,
            None => derive_struct_name(&goal.text, goal.n),
        };
        units.push(WorkUnit {
            id: format!("u{}", goal.n),
            goal_n: goal.n,
            goal_text: goal.text.clone(),
            struct_name,
            inputs: decl.map(|d| d.inputs.clone()).unwrap_or_default(),
            outputs: decl.map(|d| d.outputs.clone()).unwrap_or_default(),
            constraints: Constraints::default(),
        });
    }
    Ok(units)
}

/// Derive a CamelCase Rust struct name from goal text. Pure and deterministic.
/// Falls back to `Unit{n}` when the text yields nothing usable.
pub fn derive_struct_name(text: &str, n: u32) -> String {
    let mut name = String::new();
    for word in text.split(|c: char| !c.is_alphanumeric()) {
        if word.is_empty() {
            continue;
        }
        let mut chars = word.chars();
        if let Some(first) = chars.next() {
            for c in first.to_uppercase() {
                name.push(c);
            }
            for c in chars.as_str().chars().flat_map(|c| c.to_lowercase()) {
                name.push(c);
            }
        }
        if name.len() >= 40 {
            break;
        }
    }
    name.truncate(40);
    let starts_with_digit = name.chars().next().is_some_and(|c| c.is_ascii_digit());
    if name.is_empty() || starts_with_digit || !name.chars().all(|c| c.is_alphanumeric()) {
        return format!("Unit{n}");
    }
    name
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parser::parse;

    const SAMPLE: &str = r#"
Word-count pipeline
TYPES:
1: struct=WordCounter; in=%global:Text; out=%global:WordCount
2: in=%global:WordCount; out=%domain:Report
1. Count the words in the input text
2. Render a short report from the word count
"#;

    #[test]
    fn one_unit_per_goal() {
        let wo = parse(SAMPLE).unwrap();
        let units = partition(&wo).unwrap();
        assert_eq!(units.len(), 2);
        assert_eq!(units[0].id, "u1");
        assert_eq!(units[1].id, "u2");
    }

    #[test]
    fn struct_name_from_types_or_derived() {
        let wo = parse(SAMPLE).unwrap();
        let units = partition(&wo).unwrap();
        assert_eq!(units[0].struct_name, "WordCounter"); // explicit
        assert_eq!(units[1].struct_name, "RenderAShortReportFromTheWordCount"); // derived
    }

    #[test]
    fn types_attached() {
        let wo = parse(SAMPLE).unwrap();
        let units = partition(&wo).unwrap();
        assert_eq!(units[0].inputs, vec![TypeRef::global("Text")]);
        assert_eq!(units[0].outputs, vec![TypeRef::global("WordCount")]);
    }

    #[test]
    fn determinism_same_input_same_units() {
        let wo = parse(SAMPLE).unwrap();
        let a = partition(&wo).unwrap();
        let b = partition(&parse(SAMPLE).unwrap()).unwrap();
        assert_eq!(a, b);
        // And serialization is stable too.
        assert_eq!(
            serde_json::to_string(&a).unwrap(),
            serde_json::to_string(&b).unwrap()
        );
    }

    #[test]
    fn derive_struct_name_cases() {
        assert_eq!(derive_struct_name("Count words in text", 1), "CountWordsInText");
        assert_eq!(derive_struct_name("!!!", 3), "Unit3");
        assert_eq!(derive_struct_name("7 ate nine", 7), "Unit7"); // leading digit
        assert_eq!(derive_struct_name("", 9), "Unit9");
    }

    #[test]
    fn brief_is_bounded_envelope() {
        let wo = parse(SAMPLE).unwrap();
        let units = partition(&wo).unwrap();
        let brief = units[0].brief(&["Be pure.".to_string()]);
        assert!(brief.contains("UNIT u1"));
        assert!(brief.contains("WordCounter"));
        assert!(brief.contains("%global:Text"));
        assert!(brief.contains("at most 10 files"));
        assert!(brief.contains("Be pure."));
    }
}
