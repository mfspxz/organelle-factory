//! Isolated worktree management for factory worker units.
//!
//! Rust port of `workers/worktree.py` (TASK 4 Phase E). Each bounded work
//! unit gets its own git worktree, branched from the factory repo HEAD, so
//! LLM-generated code can never silently overwrite another unit's work.
//!
//! Hard rule: this module NEVER runs `git reset`, `git stash`, or
//! `git clean` anywhere — work is only ever added (new worktrees) or
//! removed within the sandboxed `worktrees/` directory.
//!
//! Divergence from the Python, by standing order: `destroy` runs plain
//! `git worktree remove`, NEVER `--force` (the Python used `--force`).

use sha2::{Digest, Sha256};
use std::collections::VecDeque;
use std::fs;
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// Never collected as artifacts: VCS pointers and build outputs.
const SKIP_NAMES: [&str; 5] = [".git", "target", "__pycache__", "node_modules", ".DS_Store"];

/// Worktree lifecycle failure. The message mirrors the Python
/// `WorktreeError` text so receipts and logs stay comparable.
#[derive(Debug, Clone)]
pub struct WorktreeError(pub String);

impl std::fmt::Display for WorktreeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for WorktreeError {}

pub type Result<T> = std::result::Result<T, WorktreeError>;

fn err<T>(msg: impl Into<String>) -> Result<T> {
    Err(WorktreeError(msg.into()))
}

/// The factory repo root and its `worktrees/` sandbox.
///
/// Python derived these from `__file__` (`workers/../`). The Rust binary
/// resolves them exe-relative (`scheduler/target/<profile>/factory-worker`
/// -> `<factory>/`), with the same sanity check `dispatch.rs` uses, plus a
/// `FACTORY_ROOT` env override for tests and manual runs.
#[derive(Debug, Clone)]
pub struct WorktreeRoot {
    pub repo_root: PathBuf,
    pub worktrees_root: PathBuf,
}

impl WorktreeRoot {
    pub fn for_repo(repo_root: &Path) -> Self {
        let repo_root = repo_root.to_path_buf();
        let worktrees_root = repo_root.join("worktrees");
        Self {
            repo_root,
            worktrees_root,
        }
    }

    pub fn detect() -> Result<Self> {
        if let Ok(root) = std::env::var("FACTORY_ROOT") {
            if !root.is_empty() {
                return Ok(Self::for_repo(Path::new(&root)));
            }
        }
        if let Some(root) = find_factory_root() {
            return Ok(Self::for_repo(&root));
        }
        err(
            "cannot locate the factory root (no FACTORY_ROOT, and no ancestor \
             of the executable has workers/worker.py or scheduler/Cargo.toml)",
        )
    }
}

/// Walk up from the executable's directory looking for the factory root:
/// a directory containing `workers/worker.py` (archive) or
/// `scheduler/Cargo.toml`. Bins live at `scheduler/target/<profile>/`
/// (3 levels below the root); test binaries live one level deeper in
/// `deps/`, so a fixed `../../../` is wrong for one of them — walk instead.
pub fn find_factory_root() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let mut dir = exe.parent()?.to_path_buf();
    for _ in 0..6 {
        if dir.join("workers/worker.py").exists()
            || dir.join("scheduler/Cargo.toml").exists()
        {
            return Some(realpath_lexical(&dir));
        }
        if !dir.pop() {
            break;
        }
    }
    None
}

/// Resolve a path the way Python's `os.path.realpath` does: absolute-ize,
/// resolve `.` / `..` lexically, and resolve symlinks for the components
/// that exist. Never fails on a nonexistent tail (unlike `canonicalize`).
pub fn realpath_lexical(path: &Path) -> PathBuf {
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("/"))
            .join(path)
    };
    let mut out = PathBuf::new();
    for comp in abs.components() {
        match comp {
            Component::RootDir => out.push("/"),
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            Component::Normal(name) => {
                out.push(name);
                if let Ok(canon) = out.canonicalize() {
                    out = canon;
                }
            }
            Component::Prefix(prefix) => out.push(prefix.as_os_str()),
        }
    }
    out
}

/// Resolve `path` and prove it lives strictly inside `worktrees/`.
///
/// Raises on any escape attempt (.., symlinks, the root itself).
pub fn scoped(root: &WorktreeRoot, path: &Path) -> Result<PathBuf> {
    let resolved = realpath_lexical(path);
    let sandbox = realpath_lexical(&root.worktrees_root);
    if resolved == sandbox || !resolved.starts_with(&sandbox) {
        return err(format!(
            "path escapes worktrees sandbox: '{}'",
            path.display()
        ));
    }
    Ok(resolved)
}

/// `unit_id` must match `[A-Za-z0-9][A-Za-z0-9_-]{0,63}` (same as Python).
pub fn check_unit_id(unit_id: &str) -> Result<()> {
    let valid = {
        let b = unit_id.as_bytes();
        !b.is_empty()
            && b.len() <= 64
            && b[0].is_ascii_alphanumeric()
            && b[1..]
                .iter()
                .all(|c| c.is_ascii_alphanumeric() || *c == b'_' || *c == b'-')
    };
    if !valid {
        return err(format!(
            "invalid unit_id '{unit_id}': must match [A-Za-z0-9][A-Za-z0-9_-]{{0,63}}"
        ));
    }
    Ok(())
}

struct GitOutput {
    code: i32,
    stderr: String,
}

/// Run `git` in the repo root, capturing output, with a hard timeout.
/// (Python: `subprocess.run(..., timeout=120)`.)
fn git(root: &WorktreeRoot, args: &[&str], timeout_secs: u64) -> Result<GitOutput> {
    let mut child = Command::new("git")
        .args(args)
        .current_dir(&root.repo_root)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| WorktreeError(format!("git not runnable: {e}")))?;
    let deadline = Instant::now() + Duration::from_secs(timeout_secs.max(1));
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return err(format!("git {} timed out", args.join(" ")));
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(e) => return err(format!("git not runnable: {e}")),
        }
    }
    let out = child
        .wait_with_output()
        .map_err(|e| WorktreeError(format!("git not runnable: {e}")))?;
    Ok(GitOutput {
        code: out.status.code().unwrap_or(-1),
        stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
    })
}

/// Create an isolated worktree for a unit, from repo HEAD.
///
/// Returns the absolute worktree path. Raises if the worktree already
/// exists or git fails. Never overwrites.
pub fn create(root: &WorktreeRoot, unit_id: &str) -> Result<PathBuf> {
    check_unit_id(unit_id)?;
    let path = root.worktrees_root.join(unit_id);
    if fs::symlink_metadata(&path).is_ok() {
        return err(format!(
            "worktree already exists (refusing to overwrite): {}",
            path.display()
        ));
    }
    fs::create_dir_all(&root.worktrees_root)
        .map_err(|e| WorktreeError(format!("cannot create worktrees root: {e}")))?;
    let path_s = path.to_string_lossy().into_owned();
    let result = git(root, &["worktree", "add", "--detach", &path_s, "HEAD"], 120)?;
    if result.code != 0 {
        return err(format!(
            "git worktree add failed for {unit_id}: {}",
            result.stderr.trim().chars().take(400).collect::<String>()
        ));
    }
    Ok(realpath_lexical(&path))
}

/// One collected artifact: a worktree-relative path and its sha256 hex.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Artifact {
    pub path: String,
    pub sha256: String,
}

/// Hash one file into an [`Artifact`] (worktree-relative path + sha256).
fn hash_file(full: &Path, rel: &str) -> Result<Artifact> {
    let mut h = Sha256::new();
    let mut f = match fs::File::open(full) {
        Ok(f) => f,
        Err(e) => return err(format!("cannot hash {rel}: {e}")),
    };
    let mut buf = [0u8; 65536];
    loop {
        match f.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => h.update(&buf[..n]),
            Err(e) => return err(format!("cannot hash {rel}: {e}")),
        }
    }
    Ok(Artifact {
        path: rel.to_string(),
        sha256: hex::encode(h.finalize()),
    })
}

/// Collect ONLY the files the worker wrote for one unit: the generated
/// source (`src/<unit_id>.rs`) plus the test-crate files `setup_test_crate`
/// wrote (`Cargo.toml`, `src/lib.rs`). Files that do not exist are skipped
/// (a unit that failed before crate setup has fewer artifacts, not an
/// error). Paths are sorted; `unit_id` is validated (no `..` escape via
/// the generated path).
///
/// H2 (2026-11-19): the receipt used to list the whole git worktree via
/// [`collect`] — 101 files from the factory checkout for a 1-file unit.
/// Consumers counting artifacts (and humans reading receipts) were
/// misled; assembly only ever looks for `<unit_id>.rs` anyway. The full
/// walk stays available as [`collect`] for inspection tooling.
pub fn collect_unit(root: &WorktreeRoot, path: &Path, unit_id: &str) -> Result<Vec<Artifact>> {
    check_unit_id(unit_id)?;
    let wt = scoped(root, path)?;
    if !wt.is_dir() {
        return err(format!("not a directory: '{}'", path.display()));
    }
    let mut artifacts = Vec::new();
    for rel in [
        format!("src/{unit_id}.rs"),
        "Cargo.toml".to_string(),
        "src/lib.rs".to_string(),
    ] {
        let full = wt.join(&rel);
        if full.is_file() {
            artifacts.push(hash_file(&full, &rel)?);
        }
    }
    // OQ-1 fix: a typed unit's test emits its checked-in manifest JSON
    // (`manifests/<codon>.v1.json`); the assembler carries those files
    // through to the assembly. Collect them when present (bounded: the
    // manifests dir holds one file per typed organelle in the unit).
    let manifests_dir = wt.join("manifests");
    if let Ok(rd) = fs::read_dir(&manifests_dir) {
        let mut names: Vec<String> = rd
            .flatten()
            .filter_map(|e| {
                let name = e.file_name().to_string_lossy().into_owned();
                if name.ends_with(".v1.json") && e.path().is_file() {
                    Some(name)
                } else {
                    None
                }
            })
            .collect();
        names.sort();
        for name in names.into_iter().take(16) {
            let rel = format!("manifests/{name}");
            artifacts.push(hash_file(&wt.join(&rel), &rel)?);
        }
    }
    artifacts.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(artifacts)
}

/// Walk a worktree and hash every file: `[{path, sha256}]`.
///
/// Paths are relative to the worktree root, sorted. VCS pointers and
/// build-output directories are skipped. Walk order matches Python's
/// `os.walk` (files of a directory, sorted, then subdirectories, sorted,
/// depth-first).
pub fn collect(root: &WorktreeRoot, path: &Path) -> Result<Vec<Artifact>> {
    let wt = scoped(root, path)?;
    if !wt.is_dir() {
        return err(format!("not a directory: '{}'", path.display()));
    }
    let mut artifacts = Vec::new();
    collect_dir(&wt, &wt, &mut artifacts)?;
    Ok(artifacts)
}

fn collect_dir(dir: &Path, wt_root: &Path, out: &mut Vec<Artifact>) -> Result<()> {
    // Python's os.walk ignores listdir errors (onerror=None): skip
    // unreadable directories silently.
    let entries = match fs::read_dir(dir) {
        Ok(rd) => rd,
        Err(_) => return Ok(()),
    };
    let mut names: VecDeque<(String, fs::FileType)> = VecDeque::new();
    for entry in entries.flatten() {
        if let Ok(ft) = entry.file_type() {
            names.push_back((entry.file_name().to_string_lossy().into_owned(), ft));
        }
    }
    // Sort by name (Python sorts dirnames and filenames separately, both
    // ascending; files are emitted before descending into subdirs).
    let mut sorted: Vec<_> = names.into_iter().collect();
    sorted.sort_by(|a, b| a.0.cmp(&b.0));
    let mut subdirs = Vec::new();
    for (name, ft) in sorted {
        if SKIP_NAMES.contains(&name.as_str()) {
            continue;
        }
        let full = dir.join(&name);
        if ft.is_symlink() {
            continue;
        } else if ft.is_dir() {
            subdirs.push(full);
        } else if ft.is_file() {
            let rel = full
                .strip_prefix(wt_root)
                .unwrap_or(&full)
                .to_string_lossy()
                .into_owned();
            out.push(hash_file(&full, &rel)?);
        }
    }
    for sub in subdirs {
        collect_dir(&sub, wt_root, out)?;
    }
    Ok(())
}

/// Outcome of [`destroy`]. Serializes to the same JSON shape the Python
/// returned (`{"removed": ..., "kept": ..., "path": ..., "note"?}`).
#[derive(Debug, Clone, serde::Serialize)]
pub struct DestroyStatus {
    pub removed: bool,
    pub kept: bool,
    pub path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

/// Remove a worktree. Only ever touches paths under `worktrees/`.
///
/// If `keep_on_failure` is true, the worktree is left in place for
/// inspection and nothing is removed. Otherwise the worktree is
/// unregistered with plain `git worktree remove` (never `--force`) and
/// any residue deleted.
pub fn destroy(root: &WorktreeRoot, path: &Path, keep_on_failure: bool) -> Result<DestroyStatus> {
    let wt = scoped(root, path)?;
    if keep_on_failure {
        return Ok(DestroyStatus {
            removed: false,
            kept: true,
            path: wt.display().to_string(),
            note: None,
        });
    }
    if fs::symlink_metadata(&wt).is_err() {
        return Ok(DestroyStatus {
            removed: false,
            kept: false,
            path: wt.display().to_string(),
            note: Some("already gone".to_string()),
        });
    }
    let wt_s = wt.display().to_string();
    // Plain remove, never --force (standing order; the Python used --force).
    // Like the Python, the git result is not checked: residue removal below
    // is the backstop, and `prune` cleans stale registrations.
    let _ = git(root, &["worktree", "remove", "--", &wt_s], 120);
    let _ = git(root, &["worktree", "prune"], 120);
    if fs::symlink_metadata(&wt).is_ok() {
        // Git left residue (e.g. not a registered worktree): scoped rmtree.
        let _ = scoped(root, &wt)?; // re-verify before deleting
        let ft = fs::symlink_metadata(&wt)
            .map_err(|e| WorktreeError(format!("cannot stat worktree residue: {e}")))?
            .file_type();
        if ft.is_dir() {
            fs::remove_dir_all(&wt)
                .map_err(|e| WorktreeError(format!("cannot remove worktree residue: {e}")))?;
        } else {
            fs::remove_file(&wt)
                .map_err(|e| WorktreeError(format!("cannot remove worktree residue: {e}")))?;
        }
    }
    Ok(DestroyStatus {
        removed: true,
        kept: false,
        path: wt_s,
        note: None,
    })
}
