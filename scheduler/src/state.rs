//! Assignment queue state: FIFO, persisted to `state.json`.
//!
//! Every transition rewrites the file atomically (temp file + rename), so a
//! crash can never leave a half-written queue. Reopening an existing state
//! file resumes a run instead of clobbering it.

use crate::{io_err, FactoryError, Result};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// Lifecycle of a unit. Terminal states are Done and Failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum UnitStatus {
    Pending,
    Running,
    Done,
    Failed,
}

/// One row of the queue.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct UnitState {
    pub id: String,
    pub status: UnitStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub receipt_path: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
struct StateDoc {
    units: Vec<UnitState>,
}

/// The persisted FIFO queue.
#[derive(Debug)]
pub struct FactoryState {
    path: PathBuf,
    units: Vec<UnitState>,
    /// Units found `Running` by `open()` and re-queued to `Pending`
    /// (bug-hunt wave 2 orphan recovery; see `open`). Empty unless
    /// this handle resumed a queue whose previous holder died
    /// mid-round.
    recovered: Vec<String>,
}

impl FactoryState {
    /// Open the queue at `path`. If the file exists, load and verify it covers
    /// exactly `unit_ids` (resume); otherwise create a fresh all-pending queue.
    /// Never clobbers an existing queue for a different unit set.
    pub fn open(path: &Path, unit_ids: &[String]) -> Result<Self> {
        if path.exists() {
            let mut st = Self::load(path)?;
            let existing: Vec<&str> = st.units.iter().map(|u| u.id.as_str()).collect();
            let wanted: Vec<&str> = unit_ids.iter().map(|s| s.as_str()).collect();
            if existing != wanted {
                return Err(FactoryError::State(format!(
                    "state.json covers a different unit set ({existing:?} vs {wanted:?}); refusing to clobber"
                )));
            }
            // Bug-hunt wave 2 (stale lease / holder death): a unit
            // persisted as Running is a lease held by the previous
            // scheduler process. open() runs at process start,
            // before this process has dispatched anything, and the
            // queue is single-writer (the remediator refuses to
            // reconcile or relaunch under a live scheduler), so a
            // Running unit here is orphaned by construction: its
            // holder is dead and nothing will ever complete it.
            // Left as Running it is un-dispatchable forever —
            // pending_ids only returns Pending — and the job can
            // never finish. Re-queue orphans to Pending; worktree
            // and receipt_path records are preserved so the
            // re-dispatch reuses the same worktree.
            let orphans: Vec<String> = st
                .units
                .iter()
                .filter(|u| u.status == UnitStatus::Running)
                .map(|u| u.id.clone())
                .collect();
            if !orphans.is_empty() {
                for u in st.units.iter_mut() {
                    if u.status == UnitStatus::Running {
                        u.status = UnitStatus::Pending;
                    }
                }
                st.recovered = orphans;
                st.save()?;
            }
            Ok(st)
        } else {
            let st = Self {
                path: path.to_path_buf(),
                units: unit_ids
                    .iter()
                    .map(|id| UnitState {
                        id: id.clone(),
                        status: UnitStatus::Pending,
                        worktree: None,
                        receipt_path: None,
                    })
                    .collect(),
                recovered: Vec::new(),
            };
            st.save()?;
            Ok(st)
        }
    }

    /// Load an existing state file.
    pub fn load(path: &Path) -> Result<Self> {
        let data = std::fs::read_to_string(path).map_err(|e| io_err(path_display(path), e))?;
        let doc: StateDoc = serde_json::from_str(&data).map_err(|e| FactoryError::Json {
            path: path_display(path),
            source: e,
        })?;
        Ok(Self {
            path: path.to_path_buf(),
            units: doc.units,
            recovered: Vec::new(),
        })
    }

    /// Units `open()` re-queued from `Running` to `Pending` because
    /// the process that was running them died before applying an
    /// outcome. Empty for a fresh queue or a clean resume.
    pub fn recovered_orphans(&self) -> &[String] {
        &self.recovered
    }

    /// Atomic rewrite: write temp file in the same directory, fsync it,
    /// rename, fsync the DIRECTORY, then read back and compare.
    ///
    /// Bug-hunt lane C defect 4 (host receipt persistence after restart):
    /// the old shape — plain write + rename, no fsync anywhere — made the
    /// rename durable only at the page cache's leisure. On a host crash
    /// or OS restart the directory entry could revert, silently losing
    /// the latest transitions and `receipt_path` records even though
    /// `save()` had returned Ok (the scheduler's state is the host-side
    /// record the remediator reconciles against). This ports the
    /// remediator u7 / `atomic_write_file` discipline (SPEC GAP-FR-002
    /// follow-up) into `save()`: a save that is not fsynced and
    /// read-back-verified is NOT a successful save.
    pub fn save(&self) -> Result<()> {
        let doc = StateDoc {
            units: self.units.clone(),
        };
        let data = serde_json::to_string_pretty(&doc).map_err(|e| FactoryError::Json {
            path: path_display(&self.path),
            source: e,
        })?;
        let tmp = self
            .path
            .with_extension(format!("tmp-{}", std::process::id()));
        let write_tmp = (|| -> std::io::Result<()> {
            use std::io::Write;
            let mut f = std::fs::File::create(&tmp)?;
            f.write_all(data.as_bytes())?;
            f.sync_all()
        })();
        if let Err(e) = write_tmp {
            let _ = std::fs::remove_file(&tmp);
            return Err(io_err(path_display(&tmp), e));
        }
        if let Err(e) = std::fs::rename(&tmp, &self.path) {
            let _ = std::fs::remove_file(&tmp);
            return Err(io_err(path_display(&self.path), e));
        }
        // Directory fsync: a file fsync does not necessarily make the
        // rename's directory entry durable.
        if let Some(parent) = self.path.parent() {
            if let Ok(dir) = std::fs::File::open(parent) {
                if let Err(e) = dir.sync_all() {
                    return Err(io_err(path_display(parent), e));
                }
            }
        }
        let back = std::fs::read_to_string(&self.path)
            .map_err(|e| io_err(path_display(&self.path), e))?;
        if back != data {
            return Err(FactoryError::State(format!(
                "state save read-back mismatch at {}",
                path_display(&self.path)
            )));
        }
        Ok(())
    }

    /// Transition a unit's status and persist immediately.
    ///
    /// Done and Failed are terminal: every transition out of them
    /// is refused (bug-hunt wave 2 — the unguarded any-to-any
    /// transition let a finished unit be moved back to
    /// Pending/Running and re-dispatched, resurrecting a terminal
    /// job). The refusal happens before any mutation, so a refused
    /// transition changes nothing in memory or on disk.
    pub fn transition(&mut self, id: &str, status: UnitStatus) -> Result<()> {
        let unit = self
            .units
            .iter_mut()
            .find(|u| u.id == id)
            .ok_or_else(|| FactoryError::State(format!("unknown unit `{id}`")))?;
        if matches!(unit.status, UnitStatus::Done | UnitStatus::Failed) {
            return Err(FactoryError::State(format!(
                "unit `{id}` is terminal ({:?}); refusing transition to {status:?}",
                unit.status
            )));
        }
        unit.status = status;
        self.save()
    }

    /// Record the worktree path for a unit and persist.
    pub fn set_worktree(&mut self, id: &str, worktree: &str) -> Result<()> {
        let unit = self
            .units
            .iter_mut()
            .find(|u| u.id == id)
            .ok_or_else(|| FactoryError::State(format!("unknown unit `{id}`")))?;
        unit.worktree = Some(worktree.to_string());
        self.save()
    }

    /// Record the receipt path for a unit and persist.
    pub fn set_receipt(&mut self, id: &str, receipt_path: &str) -> Result<()> {
        let unit = self
            .units
            .iter_mut()
            .find(|u| u.id == id)
            .ok_or_else(|| FactoryError::State(format!("unknown unit `{id}`")))?;
        unit.receipt_path = Some(receipt_path.to_string());
        self.save()
    }

    /// FIFO: ids of pending units in queue order, up to `limit`.
    pub fn pending_ids(&self, limit: usize) -> Vec<String> {
        self.units
            .iter()
            .filter(|u| u.status == UnitStatus::Pending)
            .take(limit)
            .map(|u| u.id.clone())
            .collect()
    }

    pub fn get(&self, id: &str) -> Option<&UnitState> {
        self.units.iter().find(|u| u.id == id)
    }

    pub fn all_done(&self) -> bool {
        !self.units.is_empty() && self.units.iter().all(|u| u.status == UnitStatus::Done)
    }

    pub fn any_failed(&self) -> bool {
        self.units.iter().any(|u| u.status == UnitStatus::Failed)
    }

    pub fn has_pending(&self) -> bool {
        self.units.iter().any(|u| u.status == UnitStatus::Pending)
    }

    pub fn units(&self) -> &[UnitState] {
        &self.units
    }
}

fn path_display(p: &Path) -> String {
    p.display().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ids() -> Vec<String> {
        vec!["u1".into(), "u2".into(), "u3".into()]
    }

    #[test]
    fn open_creates_pending_queue() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.json");
        let st = FactoryState::open(&path, &ids()).unwrap();
        assert_eq!(st.pending_ids(10), ids());
        assert!(path.exists());
    }

    #[test]
    fn transitions_persist_atomically() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.json");
        let mut st = FactoryState::open(&path, &ids()).unwrap();
        st.transition("u1", UnitStatus::Running).unwrap();
        st.set_worktree("u1", "/tmp/wt-u1").unwrap();
        st.transition("u1", UnitStatus::Done).unwrap();
        st.set_receipt("u1", "/tmp/r-u1.json").unwrap();

        // Reload from disk: everything survived.
        let st2 = FactoryState::load(&path).unwrap();
        let u1 = st2.get("u1").unwrap();
        assert_eq!(u1.status, UnitStatus::Done);
        assert_eq!(u1.worktree.as_deref(), Some("/tmp/wt-u1"));
        assert_eq!(u1.receipt_path.as_deref(), Some("/tmp/r-u1.json"));
        // No temp files left behind.
        assert!(std::fs::read_dir(dir.path()).unwrap().count() == 1);
    }

    #[test]
    fn receipt_and_status_survive_restart_reopen() {
        // Bug-hunt lane C defect 4 regression: simulate a host restart
        // by dropping the state object and resuming through `open()`
        // (the exact path a restarted scheduler takes). The unit's
        // terminal status AND its receipt_path must both come back —
        // losing the receipt record after restart is the defect.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.json");
        {
            let mut st = FactoryState::open(&path, &ids()).unwrap();
            st.transition("u1", UnitStatus::Running).unwrap();
            st.transition("u1", UnitStatus::Done).unwrap();
            st.set_receipt("u1", "/jobs/demo/receipts/units/u1.receipt.json")
                .unwrap();
        } // drop = "host" goes away
        let st2 = FactoryState::open(&path, &ids()).unwrap();
        let u1 = st2.get("u1").unwrap();
        assert_eq!(u1.status, UnitStatus::Done);
        assert_eq!(
            u1.receipt_path.as_deref(),
            Some("/jobs/demo/receipts/units/u1.receipt.json")
        );
        // The fsynced save leaves no temp file behind.
        assert!(std::fs::read_dir(dir.path()).unwrap().count() == 1);
    }

    #[test]
    fn fifo_order_skips_non_pending() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.json");
        let mut st = FactoryState::open(&path, &ids()).unwrap();
        st.transition("u1", UnitStatus::Done).unwrap();
        st.transition("u2", UnitStatus::Running).unwrap();
        assert_eq!(st.pending_ids(10), vec!["u3".to_string()]);
        assert_eq!(st.pending_ids(1), vec!["u3".to_string()]);
        assert!(st.pending_ids(0).is_empty());
    }

    #[test]
    fn open_refuses_different_unit_set() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.json");
        FactoryState::open(&path, &ids()).unwrap();
        let err = FactoryState::open(&path, &["u1".to_string(), "u9".to_string()]).unwrap_err();
        assert!(matches!(err, FactoryError::State(_)));
    }

    #[test]
    fn open_resumes_existing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.json");
        let mut st = FactoryState::open(&path, &ids()).unwrap();
        st.transition("u1", UnitStatus::Done).unwrap();
        let st2 = FactoryState::open(&path, &ids()).unwrap();
        assert_eq!(st2.get("u1").unwrap().status, UnitStatus::Done);
        assert_eq!(st2.pending_ids(10), vec!["u2".to_string(), "u3".to_string()]);
    }

    #[test]
    fn resume_recovers_orphaned_running_units() {
        // Bug-hunt wave 2 (stale lease): dispatch_round marks a unit
        // Running and persists BEFORE the worker runs. If the
        // scheduler process dies there, the on-disk Running is a
        // lease held by a dead process: pending_ids skips it
        // forever, the main loop can never dispatch it, and the job
        // can never complete. open() is the resume path — it runs
        // at process start, before any dispatch in this process —
        // so a Running unit found there is orphaned by
        // construction and must be re-queued.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.json");
        {
            let mut st = FactoryState::open(&path, &ids()).unwrap();
            st.transition("u1", UnitStatus::Running).unwrap();
            st.set_worktree("u1", "/tmp/wt-u1").unwrap();
            st.transition("u2", UnitStatus::Done).unwrap();
        } // drop = scheduler died mid-round
        let st = FactoryState::open(&path, &ids()).unwrap();
        let u1 = st.get("u1").unwrap();
        assert_eq!(u1.status, UnitStatus::Pending);
        // Worktree record survives: re-dispatch reuses the tree.
        assert_eq!(u1.worktree.as_deref(), Some("/tmp/wt-u1"));
        assert_eq!(
            st.pending_ids(10),
            vec!["u1".to_string(), "u3".to_string()]
        );
        assert_eq!(st.recovered_orphans(), vec!["u1".to_string()]);
        // Persisted, not just in memory.
        let st2 = FactoryState::load(&path).unwrap();
        assert_eq!(st2.get("u1").unwrap().status, UnitStatus::Pending);
        // Terminal neighbour untouched by the recovery.
        assert_eq!(st2.get("u2").unwrap().status, UnitStatus::Done);
    }

    #[test]
    fn terminal_states_cannot_be_resurrected() {
        // Bug-hunt wave 2: Done and Failed are documented terminal
        // ("Terminal states are Done and Failed"), but transition()
        // accepted any -> any, so a terminal unit could be moved
        // back to Pending/Running through the public API and be
        // re-dispatched — a resurrection. Refuse every transition
        // out of a terminal state.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.json");
        let mut st = FactoryState::open(&path, &ids()).unwrap();
        st.transition("u1", UnitStatus::Done).unwrap();
        assert!(st.transition("u1", UnitStatus::Pending).is_err());
        assert!(st.transition("u1", UnitStatus::Running).is_err());
        assert!(st.transition("u1", UnitStatus::Failed).is_err());
        st.transition("u2", UnitStatus::Failed).unwrap();
        assert!(st.transition("u2", UnitStatus::Pending).is_err());
        assert!(st.transition("u2", UnitStatus::Done).is_err());
        // Refused transitions changed nothing, on disk either.
        let st2 = FactoryState::load(&path).unwrap();
        assert_eq!(st2.get("u1").unwrap().status, UnitStatus::Done);
        assert_eq!(st2.get("u2").unwrap().status, UnitStatus::Failed);
    }

    #[test]
    fn transition_unknown_unit_errors() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.json");
        let mut st = FactoryState::open(&path, &ids()).unwrap();
        assert!(st.transition("u99", UnitStatus::Done).is_err());
    }
}
