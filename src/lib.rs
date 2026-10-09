//! Organelle Factory Scheduler — deterministic work partitioning and assignment.
//!
//! WORK ORDER: DETERMINISTIC ORGANELLE FACTORY (Zack, 2026-10-09)
//!
//! 95% deterministic infrastructure, 5% generative work.
//! The scheduler handles: partitioning, assignment, isolation, resource limits,
//! worktree lifecycle, result collection, integration order.
//! LLMs generate code; deterministic tooling handles everything else.

use serde::{Deserialize, Serialize};
use std::collections::{HashMap, VecDeque};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum FactoryError {
    #[error("parse: {0}")]
    Parse(String),
    #[error("partition: {0}")]
    Partition(String),
    #[error("assign: {0}")]
    Assign(String),
    #[error("worktree: {0}")]
    Worktree(String),
    #[error("io: {0}")]
    Io(String),
}

// ============================================================================
// Work Order: plain text with numbered goals
// ============================================================================

/// A single numbered goal from the work order.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Goal {
    pub number: u32,
    pub text: String,
    /// Inferred work type for partitioning. Deterministic keyword match.
    pub work_type: WorkType,
}

/// Deterministic work type classification.
/// No LLM, no semantics — keyword matching only.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum WorkType {
    /// Produces a function/component. Splittable.
    Build,
    /// Integration/glue work. Not splittable below organelle level.
    Glue,
    /// Testing/verification. Splittable by target.
    Test,
    /// Unknown — treated as Build (conservative).
    Unknown,
}

impl WorkType {
    fn classify(text: &str) -> Self {
        let lower = text.to_lowercase();
        // Deterministic keyword rules, checked in order.
        if lower.contains("test") || lower.contains("verify") || lower.contains("prove") {
            WorkType::Test
        } else if lower.contains("integrat") || lower.contains("glue") || lower.contains("compose") || lower.contains("assemble") {
            WorkType::Glue
        } else if lower.contains("build") || lower.contains("implement") || lower.contains("create") || lower.contains("write") {
            WorkType::Build
        } else {
            WorkType::Unknown
        }
    }

    /// Can this work type be split into smaller units?
    pub fn splittable(&self) -> bool {
        match self {
            WorkType::Build => true,
            WorkType::Test => true,
            WorkType::Glue => false, // Glue stays whole until components exist
            WorkType::Unknown => false, // Conservative: don't split unknown
        }
    }
}

/// Parsed work order.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkOrder {
    pub title: String,
    pub goals: Vec<Goal>,
    pub rules: Vec<String>,
}

/// Parse plain-text work order with numbered goals.
/// Format: lines starting with "N." or "N)" or "#N" are goals.
/// Non-goal lines before first goal are title; "rules" section if present.
pub fn parse_work_order(text: &str) -> Result<WorkOrder, FactoryError> {
    let mut title = String::from("untitled");
    let mut goals = Vec::new();
    let mut rules = Vec::new();
    let mut in_rules = false;
    let mut title_set = false;

    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }

        // Check for rules section
        if trimmed.to_lowercase().starts_with("rules:") || trimmed.to_lowercase().starts_with("development rules") {
            in_rules = true;
            continue;
        }

        if in_rules {
            if trimmed.starts_with('-') || trimmed.starts_with('*') {
                rules.push(trimmed[1..].trim().to_string());
            } else if !trimmed.is_empty() && !is_goal_line(trimmed) {
                // Continuation or end of rules
                if trimmed.to_lowercase().starts_with("flow:") || trimmed.to_lowercase().starts_with("execution") {
                    in_rules = false;
                } else {
                    rules.push(trimmed.to_string());
                }
            }
            continue;
        }

        // Check for numbered goal
        if let Some((num, goal_text)) = parse_goal_line(trimmed) {
            goals.push(Goal {
                number: num,
                text: goal_text.to_string(),
                work_type: WorkType::classify(goal_text),
            });
            title_set = true; // title phase over
        } else if !title_set && title == "untitled" {
            // First non-empty line is title
            title = trimmed.to_string();
            title_set = true;
        }
        // Ignore other lines (flow descriptions, etc.)
    }

    if goals.is_empty() {
        return Err(FactoryError::Parse("no numbered goals found".into()));
    }

    // Validate numbering is sequential from 1
    for (i, g) in goals.iter().enumerate() {
        if g.number != (i as u32) + 1 {
            return Err(FactoryError::Parse(
                format!("goals must be numbered sequentially from 1, got {} at position {}", g.number, i + 1)
            ));
        }
    }

    Ok(WorkOrder { title, goals, rules })
}

fn is_goal_line(line: &str) -> bool {
    parse_goal_line(line).is_some()
}

/// Parse "1. text" or "1) text" or "#1 text" → (1, "text")
fn parse_goal_line(line: &str) -> Option<(u32, &str)> {
    let trimmed = line.trim();
    
    // Try "N. " or "N) "
    for sep in &[". ", ") "] {
        if let Some(dot_pos) = trimmed.find(sep) {
            let num_str = &trimmed[..dot_pos];
            if let Ok(num) = num_str.parse::<u32>() {
                let text = trimmed[dot_pos + sep.len()..].trim();
                if !text.is_empty() {
                    return Some((num, text));
                }
            }
        }
    }
    
    // Try "#N "
    if trimmed.starts_with('#') {
        let rest = &trimmed[1..];
        if let Some(space_pos) = rest.find(' ') {
            if let Ok(num) = rest[..space_pos].parse::<u32>() {
                let text = rest[space_pos + 1..].trim();
                if !text.is_empty() {
                    return Some((num, text));
                }
            }
        }
    }
    
    None
}

// ============================================================================
// Work Unit: bounded, typed, assignable
// ============================================================================

/// A bounded work unit. The thing that gets assigned to a worker.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkUnit {
    pub id: String,           // deterministic: "wo-<goal>-<seq>"
    pub goal_number: u32,
    pub work_type: WorkType,
    pub brief: String,        // bounded prompt for the worker
    pub max_files: u32,       // resource limit
    pub max_lines: u32,       // resource limit
    pub depends_on: Vec<String>, // unit IDs that must complete first
}

impl WorkUnit {
    fn new(goal: &Goal, seq: u32, brief: String) -> Self {
        Self {
            id: format!("wo-{}-{}", goal.number, seq),
            goal_number: goal.number,
            work_type: goal.work_type,
            brief,
            // Default resource limits. Conservative.
            max_files: 10,
            max_lines: 1000,
            depends_on: Vec::new(),
        }
    }
}

/// Deterministically partition goals into work units.
/// Rules:
/// - Glue goals → single unit (not splittable)
/// - Build/Test goals → single unit per goal (v1: no sub-splitting)
///   (v2 could split by file/component, but v1 keeps it simple per "very simple")
/// - Units are ordered by goal number (deterministic)
/// - Glue units depend on all Build/Test units from earlier goals
pub fn partition(work_order: &WorkOrder) -> Result<Vec<WorkUnit>, FactoryError> {
    let mut units = Vec::new();
    let mut build_unit_ids: Vec<String> = Vec::new();

    for goal in &work_order.goals {
        // v1: one unit per goal. Simple, deterministic.
        // The work_type determines if it COULD split, but v1 doesn't.
        let brief = format!(
            "Goal {} [{}]: {}\n\nConstraints: max {} files, max {} lines. Stay in scope. Test your work.",
            goal.number,
            format!("{:?}", goal.work_type).to_lowercase(),
            goal.text,
            10, 1000,
        );
        let mut unit = WorkUnit::new(goal, 0, brief);

        // Glue depends on all prior build/test units
        if goal.work_type == WorkType::Glue {
            unit.depends_on = build_unit_ids.clone();
        }

        if goal.work_type == WorkType::Build || goal.work_type == WorkType::Test {
            build_unit_ids.push(unit.id.clone());
        }

        units.push(unit);
    }

    if units.is_empty() {
        return Err(FactoryError::Partition("no units produced".into()));
    }

    Ok(units)
}

// ============================================================================
// Assignment Queue: deterministic, capacity-aware
// ============================================================================

/// Provider capacity. Hard limits, not estimates.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProviderCapacity {
    pub name: String,
    pub max_parallel: u32,
    pub rpm_limit: u32,       // requests per minute (verified, not assumed)
}

/// A worker slot.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkerSlot {
    pub provider: String,
    pub slot_index: u32,
}

/// Assignment: which unit goes to which provider slot.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Assignment {
    pub unit_id: String,
    pub provider: String,
    pub slot_index: u32,
    /// Deterministic ordering key.
    pub sequence: u32,
}

/// Deterministic assignment queue.
/// 
/// Rules:
/// - Units with unmet dependencies are not assignable (wait)
/// - Assign in unit ID order (deterministic)
/// - Round-robin across providers by capacity (deterministic)
/// - Never exceed provider max_parallel
pub struct AssignmentQueue {
    pending: VecDeque<WorkUnit>,
    completed: HashMap<String, bool>,
    providers: Vec<ProviderCapacity>,
    /// provider name → active assignments count
    active: HashMap<String, u32>,
    sequence: u32,
}

impl AssignmentQueue {
    pub fn new(units: Vec<WorkUnit>, providers: Vec<ProviderCapacity>) -> Self {
        // Sort by ID for determinism
        let mut sorted = units;
        sorted.sort_by(|a, b| a.id.cmp(&b.id));
        Self {
            pending: sorted.into(),
            completed: HashMap::new(),
            providers,
            active: HashMap::new(),
            sequence: 0,
        }
    }

    /// Check if a unit's dependencies are met.
    fn dependencies_met(&self, unit: &WorkUnit) -> bool {
        unit.depends_on.iter().all(|dep| self.completed.get(dep).copied().unwrap_or(false))
    }

    /// Get next assignable unit. Returns None if nothing ready.
    pub fn next(&mut self) -> Option<(WorkUnit, Assignment)> {
        // Find first unit with met dependencies (in order)
        let idx = self.pending.iter().position(|u| self.dependencies_met(u))?;
        let unit = self.pending.remove(idx)?;

        // Find provider with capacity, round-robin by sequence
        // Deterministic: iterate providers in order, pick first with capacity
        for provider in &self.providers {
            let active = self.active.get(&provider.name).copied().unwrap_or(0);
            if active < provider.max_parallel {
                let slot = active; // next free slot
                self.active.insert(provider.name.clone(), active + 1);
                let assignment = Assignment {
                    unit_id: unit.id.clone(),
                    provider: provider.name.clone(),
                    slot_index: slot,
                    sequence: self.sequence,
                };
                self.sequence += 1;
                return Some((unit, assignment));
            }
        }

        // No capacity: put unit back at front (deterministic)
        self.pending.push_front(unit);
        None
    }

    /// Mark a unit complete. Frees the provider slot.
    pub fn complete(&mut self, unit_id: &str, provider: &str) {
        self.completed.insert(unit_id.to_string(), true);
        if let Some(count) = self.active.get_mut(provider) {
            *count = count.saturating_sub(1);
        }
    }

    /// Mark a unit failed. It goes back to pending (retry) or is dropped.
    /// v1: retry once, then drop with receipt.
    pub fn fail(&mut self, unit: WorkUnit, _provider: &str, retry: bool) {
        if retry {
            self.pending.push_back(unit);
        } else {
            self.completed.insert(unit.id.clone(), false);
        }
        // Note: caller must also decrement active count via complete()
    }

    pub fn pending_count(&self) -> usize {
        self.pending.len()
    }

    pub fn completed_count(&self) -> usize {
        self.completed.values().filter(|&&v| v).count()
    }

    pub fn is_done(&self) -> bool {
        self.pending.is_empty()
    }
}

// ============================================================================
// Receipt: what actually happened
// ============================================================================

/// Receipt for a completed work unit. Not a claim — evidence.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UnitReceipt {
    pub unit_id: String,
    pub provider: String,
    pub started_at: String,  // ISO UTC
    pub finished_at: String, // ISO UTC
    pub files_created: Vec<String>,
    pub files_modified: Vec<String>,
    pub tests_run: u32,
    pub tests_passed: u32,
    pub success: bool,
    pub notes: String,
}

// ============================================================================
// Tests
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE_ORDER: &str = r#"
DETERMINISTIC ORGANELLE FACTORY

1. Build the work-order parser
2. Build the partitioner
3. Build the assignment queue
4. Integrate the components into a scheduler
5. Test the full pipeline

Rules:
- Keep it simple
- Test actual behavior
"#;

    #[test]
    fn parse_numbered_goals() {
        let wo = parse_work_order(SAMPLE_ORDER).unwrap();
        assert_eq!(wo.goals.len(), 5);
        assert_eq!(wo.goals[0].number, 1);
        assert_eq!(wo.goals[4].number, 5);
        assert!(wo.goals[0].text.contains("parser"));
    }

    #[test]
    fn parse_classifies_work_types() {
        let wo = parse_work_order(SAMPLE_ORDER).unwrap();
        assert_eq!(wo.goals[0].work_type, WorkType::Build);
        assert_eq!(wo.goals[3].work_type, WorkType::Glue); // "Integrate"
        assert_eq!(wo.goals[4].work_type, WorkType::Test);
    }

    #[test]
    fn parse_rejects_no_goals() {
        let result = parse_work_order("Just a title\nNo goals here");
        assert!(result.is_err());
    }

    #[test]
    fn parse_rejects_nonsequential() {
        let result = parse_work_order("Title\n1. First\n3. Third");
        assert!(result.is_err());
    }

    #[test]
    fn partition_creates_units() {
        let wo = parse_work_order(SAMPLE_ORDER).unwrap();
        let units = partition(&wo).unwrap();
        assert_eq!(units.len(), 5);
        assert_eq!(units[0].id, "wo-1-0");
    }

    #[test]
    fn partition_glue_depends_on_builds() {
        let wo = parse_work_order(SAMPLE_ORDER).unwrap();
        let units = partition(&wo).unwrap();
        // Goal 4 is Glue, should depend on goals 1-3 (Build)
        let glue = &units[3];
        assert_eq!(glue.work_type, WorkType::Glue);
        assert!(glue.depends_on.contains(&"wo-1-0".to_string()));
        assert!(glue.depends_on.contains(&"wo-2-0".to_string()));
        assert!(glue.depends_on.contains(&"wo-3-0".to_string()));
        // Goal 5 is Test, should NOT have dependencies (it's not glue)
        assert!(units[4].depends_on.is_empty());
    }

    #[test]
    fn queue_assigns_in_order() {
        let wo = parse_work_order(SAMPLE_ORDER).unwrap();
        let units = partition(&wo).unwrap();
        let providers = vec![
            ProviderCapacity { name: "local".into(), max_parallel: 2, rpm_limit: 60 },
        ];
        let mut queue = AssignmentQueue::new(units, providers);
        
        // First three are Build (no deps), should assign in order
        let (u1, a1) = queue.next().unwrap();
        assert_eq!(u1.id, "wo-1-0");
        assert_eq!(a1.sequence, 0);
        
        let (u2, _) = queue.next().unwrap();
        assert_eq!(u2.id, "wo-2-0");
        
        // Complete them
        queue.complete("wo-1-0", "local");
        queue.complete("wo-2-0", "local");
        
        let (u3, _) = queue.next().unwrap();
        assert_eq!(u3.id, "wo-3-0");
        queue.complete("wo-3-0", "local");
        
        // Now glue (wo-4-0) deps are met
        let (u4, _) = queue.next().unwrap();
        assert_eq!(u4.id, "wo-4-0");
    }

    #[test]
    fn queue_respects_dependencies() {
        let wo = parse_work_order(SAMPLE_ORDER).unwrap();
        let units = partition(&wo).unwrap();
        let providers = vec![
            ProviderCapacity { name: "local".into(), max_parallel: 10, rpm_limit: 60 },
        ];
        let mut queue = AssignmentQueue::new(units, providers);
        
        // Drain build units without completing
        queue.next(); // wo-1-0
        queue.next(); // wo-2-0
        // wo-3-0 is next but let's check glue isn't assigned yet
        // Actually wo-3-0 has no deps, so it assigns. Then glue blocks.
        queue.next(); // wo-3-0
        
        // Glue (wo-4-0) should NOT assign yet (deps not met)
        // But wo-5-0 (Test, no deps) SHOULD assign
        let (u, _) = queue.next().unwrap();
        assert_eq!(u.id, "wo-5-0", "test unit should assign before glue deps met");
        
        // Now nothing left except glue which is blocked
        assert!(queue.next().is_none());
    }

    #[test]
    fn queue_respects_capacity() {
        let wo = parse_work_order("T\n1. Build a\n2. Build b\n3. Build c").unwrap();
        let units = partition(&wo).unwrap();
        let providers = vec![
            ProviderCapacity { name: "local".into(), max_parallel: 1, rpm_limit: 60 },
        ];
        let mut queue = AssignmentQueue::new(units, providers);
        
        // Only one at a time
        assert!(queue.next().is_some());
        assert!(queue.next().is_none()); // at capacity
        
        queue.complete("wo-1-0", "local");
        assert!(queue.next().is_some()); // slot freed
    }

    #[test]
    fn deterministic_across_runs() {
        // Same input → same assignment order. Twice.
        for _ in 0..2 {
            let wo = parse_work_order(SAMPLE_ORDER).unwrap();
            let units = partition(&wo).unwrap();
            let providers = vec![
                ProviderCapacity { name: "a".into(), max_parallel: 2, rpm_limit: 60 },
                ProviderCapacity { name: "b".into(), max_parallel: 2, rpm_limit: 60 },
            ];
            let mut queue = AssignmentQueue::new(units, providers);
            let (u1, a1) = queue.next().unwrap();
            assert_eq!(u1.id, "wo-1-0");
            assert_eq!(a1.provider, "a"); // deterministic provider choice
        }
    }
}
