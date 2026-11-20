//! Work-order parser: plain text → [`WorkOrder`].
//!
//! Deterministic, no LLM. Grammar:
//!
//! ```text
//! <title>                      (first non-empty, non-section line)
//! RULES:                       (optional; lines until first goal or next section)
//! - keep it pure
//! TYPES:                       (optional; one line per goal)
//! 1: struct=WordCounter; in=%global:Text; out=%global:WordCount
//! WIRING:                      (optional; goal.output -> goal.input)
//! 1.0 -> 2.0
//! DEPS:                        (optional; extra deps for every unit crate
//!                              and the assembly crate — OQ-1 fix)
//! organelle-typed = path:/home/hatch/workspace/organelles/crates/organelle-typed
//! TYPED:                       (optional; goal numbers that are typed
//!                              organelles — OQ-1 fix)
//! 1
//! 1. Count the words           (goals: ^\d+\.\s+)
//! 2. Render a report
//! ```
//!
//! Section headers are case-insensitive (`rules:`, `TYPES:`, …).
//! A `TYPES:` line: `N: [struct=Name;] in=%layer:A,%layer:B; out=%layer:C`.
//! A `WIRING:` line: `<goal>.<out_idx> -> <goal>.<in_idx>`.
//! A `DEPS:` line: `name = path:/abs/path` or `name = version:1.2[.3]`
//! (optionally `;features:a,b` on version deps). Path deps are
//! validated at render time (absolute, under the workspace, a crate).
//! A `TYPED:` line: one goal number per line; the goal's unit must
//! implement `organelle_typed::TypedOrganelle` (enforced by the
//! typedness check in the worker and the assembler).

use crate::typed::{parse_dep_line, DepSpec};
use crate::{FactoryError, Result};
use organelle_core::{Layer, TypeRef};
use std::collections::HashMap;

/// One numbered goal from the work order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GoalSpec {
    pub n: u32,
    pub text: String,
}

/// Declared types for one goal, from the TYPES: block.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TypeDecl {
    /// Explicit Rust struct name for the unit. Derived from goal text if absent.
    pub struct_name: Option<String>,
    pub inputs: Vec<TypeRef>,
    pub outputs: Vec<TypeRef>,
}

/// One wiring edge: output `from_out` of the unit for goal `from_goal`
/// feeds input `to_in` of the unit for goal `to_goal`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WireSpec {
    pub from_goal: u32,
    pub from_out: usize,
    pub to_goal: u32,
    pub to_in: usize,
}

/// Parsed work order.
#[derive(Debug, Clone)]
pub struct WorkOrder {
    pub title: String,
    pub rules: Vec<String>,
    pub goals: Vec<GoalSpec>,
    /// Goal number → type declaration. Goals without an entry get empty types.
    pub types: HashMap<u32, TypeDecl>,
    pub wiring: Vec<WireSpec>,
    /// Extra dependencies for every unit crate and the assembly crate
    /// (OQ-1 fix: WO-driven dep injection). The 8 defaults are always
    /// present; these ride alongside them.
    pub deps: Vec<DepSpec>,
    /// Goal numbers whose units are TYPED organelles (OQ-1 fix): they
    /// implement `organelle_typed::TypedOrganelle` and compose via the
    /// typed dispatcher instead of `Composed`. Sorted, deduplicated.
    pub typed_goals: Vec<u32>,
}

/// Parse plain-text work order. Deterministic: same bytes → same [`WorkOrder`].
pub fn parse(text: &str) -> Result<WorkOrder> {
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Section {
        None,
        Rules,
        Types,
        Wiring,
        Deps,
        Typed,
    }

    let mut title: Option<String> = None;
    let mut rules: Vec<String> = Vec::new();
    let mut goals: Vec<GoalSpec> = Vec::new();
    let mut types_lines: Vec<String> = Vec::new();
    let mut wiring_lines: Vec<String> = Vec::new();
    let mut deps_lines: Vec<String> = Vec::new();
    let mut typed_lines: Vec<String> = Vec::new();
    let mut section = Section::None;

    for raw_line in text.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        match line.to_lowercase().as_str() {
            "rules:" => {
                section = Section::Rules;
                continue;
            }
            "types:" => {
                section = Section::Types;
                continue;
            }
            "wiring:" => {
                section = Section::Wiring;
                continue;
            }
            "deps:" => {
                section = Section::Deps;
                continue;
            }
            "typed:" => {
                section = Section::Typed;
                continue;
            }
            _ => {}
        }

        if let Some((n, goal_text)) = parse_goal_line(line) {
            if goals.iter().any(|g: &GoalSpec| g.n == n) {
                return Err(FactoryError::Parse(format!("duplicate goal number {n}")));
            }
            goals.push(GoalSpec {
                n,
                text: goal_text.to_string(),
            });
            section = Section::None; // goals end any section
            continue;
        }

        if title.is_none() {
            title = Some(line.to_string());
            continue;
        }

        match section {
            Section::None => { /* free prose outside sections is ignored */ }
            Section::Rules => rules.push(line.to_string()),
            Section::Types => types_lines.push(line.to_string()),
            Section::Wiring => wiring_lines.push(line.to_string()),
            Section::Deps => deps_lines.push(line.to_string()),
            Section::Typed => typed_lines.push(line.to_string()),
        }
    }

    if goals.is_empty() {
        return Err(FactoryError::Parse(
            "no numbered goals found (expected lines like `1. Do the thing`)".into(),
        ));
    }
    goals.sort_by_key(|g| g.n);

    let mut types: HashMap<u32, TypeDecl> = HashMap::new();
    for tl in &types_lines {
        let (n, decl) = parse_types_line(tl)?;
        if !goals.iter().any(|g| g.n == n) {
            return Err(FactoryError::Parse(format!(
                "TYPES: entry for unknown goal {n}"
            )));
        }
        if types.insert(n, decl).is_some() {
            return Err(FactoryError::Parse(format!(
                "TYPES: duplicate entry for goal {n}"
            )));
        }
    }

    let mut wiring: Vec<WireSpec> = Vec::new();
    for wl in &wiring_lines {
        let spec = parse_wiring_line(wl)?;
        for g in [spec.from_goal, spec.to_goal] {
            if !goals.iter().any(|goal| goal.n == g) {
                return Err(FactoryError::Parse(format!(
                    "WIRING: references unknown goal {g}"
                )));
            }
        }
        wiring.push(spec);
    }

    let mut deps: Vec<DepSpec> = Vec::new();
    for dl in &deps_lines {
        let dep = parse_dep_line(dl).map_err(FactoryError::Parse)?;
        if deps.iter().any(|d| d.name == dep.name) {
            return Err(FactoryError::Parse(format!(
                "DEPS: duplicate entry for `{}`",
                dep.name
            )));
        }
        deps.push(dep);
    }

    let mut typed_goals: Vec<u32> = Vec::new();
    for tl in &typed_lines {
        let n: u32 = tl.trim().parse().map_err(|_| {
            FactoryError::Parse(format!(
                "TYPED: bad goal number `{tl}` (want one goal number per line)"
            ))
        })?;
        if !goals.iter().any(|g| g.n == n) {
            return Err(FactoryError::Parse(format!(
                "TYPED: references unknown goal {n}"
            )));
        }
        if !typed_goals.contains(&n) {
            typed_goals.push(n);
        }
    }
    typed_goals.sort_unstable();

    // Fail-closed: a typed goal needs the typed crate. Without it the
    // unit cannot compile — better a parse error here than a confusing
    // compile failure in the worker.
    if !typed_goals.is_empty() && !deps.iter().any(|d| d.name == "organelle-typed") {
        return Err(FactoryError::Parse(
            "TYPED: typed goals need `organelle-typed` in DEPS: \
             (e.g. `organelle-typed = path:/home/hatch/workspace/organelles/crates/organelle-typed`)"
                .into(),
        ));
    }

    Ok(WorkOrder {
        title: title.unwrap_or_else(|| "untitled".to_string()),
        rules,
        goals,
        types,
        wiring,
        deps,
        typed_goals,
    })
}

/// Match `^\d+\.\s+` → (number, text). The `1.0 -> 2.0` wiring shape does NOT
/// match (no whitespace after the dot); `TYPES:` lines use `:` not `.`.
fn parse_goal_line(line: &str) -> Option<(u32, &str)> {
    let dot = line.find('.')?;
    let num_str = line[..dot].trim();
    if num_str.is_empty() || !num_str.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let n: u32 = num_str.parse().ok()?;
    let rest = &line[dot + 1..];
    if !rest.starts_with(|c: char| c.is_whitespace()) {
        return None;
    }
    let text = rest.trim();
    if text.is_empty() {
        return None;
    }
    Some((n, text))
}

/// Parse one TYPES: line: `N: [struct=Name;] in=%layer:A,%layer:B; out=%layer:C`.
fn parse_types_line(line: &str) -> Result<(u32, TypeDecl)> {
    let (num_s, rest) = line
        .split_once(':')
        .ok_or_else(|| FactoryError::Parse(format!("TYPES: missing ':' in `{line}`")))?;
    let n: u32 = num_s
        .trim()
        .parse()
        .map_err(|_| FactoryError::Parse(format!("TYPES: bad goal number in `{line}`")))?;

    let mut decl = TypeDecl::default();
    for part in rest.split(';') {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        let (key, val) = part
            .split_once('=')
            .ok_or_else(|| FactoryError::Parse(format!("TYPES: missing '=' in `{part}`")))?;
        match key.trim().to_lowercase().as_str() {
            "struct" => {
                let name = val.trim();
                if !is_rust_ident(name) {
                    return Err(FactoryError::Parse(format!(
                        "TYPES: `{name}` is not a valid Rust struct name"
                    )));
                }
                decl.struct_name = Some(name.to_string());
            }
            "in" => decl.inputs = parse_typeref_list(val)?,
            "out" => decl.outputs = parse_typeref_list(val)?,
            other => {
                return Err(FactoryError::Parse(format!(
                    "TYPES: unknown key `{other}` (want struct/in/out)"
                )))
            }
        }
    }
    Ok((n, decl))
}

fn parse_typeref_list(s: &str) -> Result<Vec<TypeRef>> {
    let mut out = Vec::new();
    for item in s.split(',') {
        let item = item.trim();
        if item.is_empty() {
            continue;
        }
        out.push(parse_type_ref(item).ok_or_else(|| {
            FactoryError::Parse(format!(
                "TYPES: bad type ref `{item}` (want %global:Name / %domain:Name / %client:Name)"
            ))
        })?);
    }
    Ok(out)
}

/// Parse `%layer:Name` → [`TypeRef`].
pub fn parse_type_ref(s: &str) -> Option<TypeRef> {
    let s = s.trim();
    let (layer_s, name) = s.split_once(':')?;
    let layer = match layer_s {
        "%global" => Layer::Global,
        "%domain" => Layer::Domain,
        "%client" => Layer::Client,
        _ => return None,
    };
    let name = name.trim();
    if name.is_empty() || !name.chars().all(|c| c.is_alphanumeric() || c == '_') {
        return None;
    }
    Some(TypeRef::new(layer, name))
}

/// Parse one WIRING: line: `<goal>.<out> -> <goal>.<in>`, e.g. `1.0 -> 2.0`.
fn parse_wiring_line(line: &str) -> Result<WireSpec> {
    let (left, right) = line
        .split_once("->")
        .ok_or_else(|| FactoryError::Parse(format!("WIRING: missing '->' in `{line}`")))?;
    let (from_goal, from_out) = parse_wire_endpoint(left)?;
    let (to_goal, to_in) = parse_wire_endpoint(right)?;
    Ok(WireSpec {
        from_goal,
        from_out,
        to_goal,
        to_in,
    })
}

fn parse_wire_endpoint(s: &str) -> Result<(u32, usize)> {
    let (g, o) = s
        .trim()
        .split_once('.')
        .ok_or_else(|| FactoryError::Parse(format!("WIRING: bad endpoint `{s}` (want G.O)")))?;
    let goal: u32 = g
        .trim()
        .parse()
        .map_err(|_| FactoryError::Parse(format!("WIRING: bad goal number in `{s}`")))?;
    let idx: usize = o
        .trim()
        .parse()
        .map_err(|_| FactoryError::Parse(format!("WIRING: bad port index in `{s}`")))?;
    Ok((goal, idx))
}

fn is_rust_ident(s: &str) -> bool {
    let mut chars = s.chars();
    match chars.next() {
        Some(c) if c.is_alphabetic() || c == '_' => {}
        _ => return false,
    }
    chars.all(|c| c.is_alphanumeric() || c == '_')
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = r#"
Word-count pipeline
RULES:
- Keep functions pure and total.
- Every unit must include unit tests.
TYPES:
1: struct=WordCounter; in=%global:Text; out=%global:WordCount
2: struct=WordReport; in=%global:WordCount; out=%domain:Report
WIRING:
1.0 -> 2.0
1. Count the words in the input text
2. Render a short report from the word count
"#;

    #[test]
    fn parses_title_goals_rules() {
        let wo = parse(SAMPLE).unwrap();
        assert_eq!(wo.title, "Word-count pipeline");
        assert_eq!(wo.goals.len(), 2);
        assert_eq!(wo.goals[0].n, 1);
        assert_eq!(wo.goals[0].text, "Count the words in the input text");
        assert_eq!(wo.rules.len(), 2);
        assert!(wo.rules[0].contains("pure"));
    }

    #[test]
    fn parses_types_block() {
        let wo = parse(SAMPLE).unwrap();
        let d1 = wo.types.get(&1).expect("goal 1 types");
        assert_eq!(d1.struct_name.as_deref(), Some("WordCounter"));
        assert_eq!(d1.inputs, vec![TypeRef::global("Text")]);
        assert_eq!(d1.outputs, vec![TypeRef::global("WordCount")]);
        let d2 = wo.types.get(&2).expect("goal 2 types");
        assert_eq!(d2.inputs, vec![TypeRef::global("WordCount")]);
        assert_eq!(d2.outputs, vec![TypeRef::domain("Report")]);
    }

    #[test]
    fn parses_wiring_block() {
        let wo = parse(SAMPLE).unwrap();
        assert_eq!(wo.wiring.len(), 1);
        assert_eq!(
            wo.wiring[0],
            WireSpec {
                from_goal: 1,
                from_out: 0,
                to_goal: 2,
                to_in: 0
            }
        );
    }

    #[test]
    fn wiring_line_is_not_a_goal() {
        // "1.0 -> 2.0" must not parse as goal 1 with text "0 -> 2.0".
        assert!(parse_goal_line("1.0 -> 2.0").is_none());
        assert!(parse_goal_line("1. Count words").is_some());
        assert!(parse_goal_line("12) paren style").is_none()); // only "N. " counts
    }

    #[test]
    fn rejects_no_goals() {
        assert!(parse("Just a title\nNo goals here").is_err());
    }

    #[test]
    fn rejects_duplicate_goals() {
        assert!(parse("T\n1. First\n1. Again").is_err());
    }

    #[test]
    fn rejects_types_for_unknown_goal() {
        assert!(parse("T\nTYPES:\n9: in=%global:Text\n1. Only goal").is_err());
    }

    #[test]
    fn rejects_wiring_for_unknown_goal() {
        assert!(parse("T\nWIRING:\n1.0 -> 5.0\n1. Only goal").is_err());
    }

    #[test]
    fn rejects_bad_typeref() {
        assert!(parse("T\nTYPES:\n1: in=Text\n1. Goal").is_err());
        assert!(parse("T\nTYPES:\n1: in=%weird:Text\n1. Goal").is_err());
    }

    #[test]
    fn rejects_bad_struct_name() {
        assert!(parse("T\nTYPES:\n1: struct=not-a-struct\n1. Goal").is_err());
    }

    #[test]
    fn goals_sorted_by_number() {
        let wo = parse("T\n2. Second\n1. First").unwrap();
        assert_eq!(wo.goals[0].n, 1);
        assert_eq!(wo.goals[1].n, 2);
    }

    #[test]
    fn minimal_order_parses() {
        let wo = parse("Do stuff\n1. One thing\n2. Another").unwrap();
        assert_eq!(wo.title, "Do stuff");
        assert!(wo.rules.is_empty());
        assert!(wo.types.is_empty());
        assert!(wo.wiring.is_empty());
        assert!(wo.deps.is_empty());
        assert!(wo.typed_goals.is_empty());
    }

    #[test]
    fn parses_deps_and_typed_sections() {
        let wo = parse(
            "Typed probe\n\
             DEPS:\n\
             organelle-typed = path:/home/hatch/workspace/organelles/crates/organelle-typed\n\
             organelle-host = path:/home/hatch/workspace/organelles/crates/organelle-host\n\
             TYPED:\n\
             1\n\
             1. Implement a typed adapter\n\
             2. Plain second goal\n",
        )
        .unwrap();
        assert_eq!(wo.deps.len(), 2);
        assert_eq!(wo.deps[0].name, "organelle-typed");
        assert_eq!(wo.deps[1].name, "organelle-host");
        assert_eq!(wo.typed_goals, vec![1]);
    }

    #[test]
    fn rejects_bad_deps_and_typed() {
        // Duplicate dep name.
        assert!(parse(
            "T\nDEPS:\nfoo = version:1.0\nfoo = version:2.0\n1. Goal"
        )
        .is_err());
        // Default dep override.
        assert!(parse("T\nDEPS:\nserde = version:1.0\n1. Goal").is_err());
        // Malformed dep line.
        assert!(parse("T\nDEPS:\nnot a dep line\n1. Goal").is_err());
        // TYPED references an unknown goal.
        assert!(parse("T\nTYPED:\n9\n1. Goal").is_err());
        // TYPED line is not a number.
        assert!(parse("T\nTYPED:\nall\n1. Goal").is_err());
        // TYPED without the organelle-typed dep is a parse error.
        assert!(parse("T\nTYPED:\n1\n1. Goal").is_err());
    }

    #[test]
    fn typed_goals_sorted_and_deduped() {
        let wo = parse(
            "T\nDEPS:\norganelle-typed = path:/home/hatch/workspace/organelles/crates/organelle-typed\nTYPED:\n2\n1\n2\n1. A\n2. B",
        )
        .unwrap();
        assert_eq!(wo.typed_goals, vec![1, 2]);
    }

    #[test]
    fn deterministic_twice() {
        let a = parse(SAMPLE).unwrap();
        let b = parse(SAMPLE).unwrap();
        assert_eq!(a.title, b.title);
        assert_eq!(a.goals, b.goals);
        assert_eq!(a.rules, b.rules);
        assert_eq!(a.wiring, b.wiring);
        assert_eq!(a.types.get(&1), b.types.get(&1));
    }
}
