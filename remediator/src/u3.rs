use organelle_core::{Layer, MutationClass, Organelle, OrganelleError, TypeRef, TypedValue};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::Path;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProcInfo {
    pub pid: i64,
    pub exe_realpath: String,
    pub cmdline: String,
    pub cpu_ticks: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Liveness {
    pub scheduler_pids: Vec<i64>,
    pub worker_pids: Vec<i64>,
    pub scheduler_count: usize,
    pub worker_count: usize,
}

#[derive(Debug, thiserror::Error)]
pub enum ProcError {
    #[error("proc root missing: {0}")]
    MissingProcRoot(String),
    #[error("io error: {0}")]
    Io(String),
}

fn parse_stat_ticks(stat_path: &Path) -> i64 {
    let content = match fs::read_to_string(stat_path) {
        Ok(c) => c,
        Err(_) => return -1,
    };
    let close = match content.rfind(')') {
        Some(i) => i,
        None => return -1,
    };
    let rest = &content[close + 1..];
    let tokens: Vec<&str> = rest.split_whitespace().collect();
    if tokens.len() < 13 {
        return -1;
    }
    let utime: i64 = match tokens[11].parse() {
        Ok(v) => v,
        Err(_) => return -1,
    };
    let stime: i64 = match tokens[12].parse() {
        Ok(v) => v,
        Err(_) => return -1,
    };
    utime + stime
}

pub fn list_processes(proc_root: &str) -> Result<Vec<ProcInfo>, ProcError> {
    let root = Path::new(proc_root);
    let entries = match fs::read_dir(root) {
        Ok(e) => e,
        Err(_) => return Err(ProcError::MissingProcRoot(proc_root.to_string())),
    };
    let mut out: Vec<ProcInfo> = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name_str = match name.to_str() {
            Some(s) => s,
            None => continue,
        };
        if name_str.is_empty() || !name_str.chars().all(|c| c.is_ascii_digit()) {
            continue;
        }
        let pid: i64 = match name_str.parse() {
            Ok(p) => p,
            Err(_) => continue,
        };
        let pid_dir = root.join(name_str);
        let exe_link = pid_dir.join("exe");
        let exe_target = match fs::read_link(&exe_link) {
            Ok(t) => t,
            Err(_) => continue,
        };
        let exe_realpath = match fs::canonicalize(&exe_target) {
            Ok(p) => p.to_string_lossy().to_string(),
            Err(_) => continue,
        };
        let cmdline_path = pid_dir.join("cmdline");
        let cmdline = match fs::read(&cmdline_path) {
            Ok(bytes) => {
                let replaced: Vec<u8> = bytes
                    .iter()
                    .map(|&b| if b == 0 { b' ' } else { b })
                    .collect();
                String::from_utf8_lossy(&replaced).to_string()
            }
            Err(_) => String::new(),
        };
        let cpu_ticks = parse_stat_ticks(&pid_dir.join("stat"));
        out.push(ProcInfo {
            pid,
            exe_realpath,
            cmdline,
            cpu_ticks,
        });
    }
    out.sort_by_key(|p| p.pid);
    Ok(out)
}

pub fn liveness(
    proc_root: &str,
    scheduler_binary: &str,
    worker_binary: &str,
) -> Result<Liveness, ProcError> {
    let sched_canon = fs::canonicalize(scheduler_binary)
        .map_err(|_| ProcError::Io(format!("cannot canonicalize: {}", scheduler_binary)))?;
    let worker_canon = fs::canonicalize(worker_binary)
        .map_err(|_| ProcError::Io(format!("cannot canonicalize: {}", worker_binary)))?;
    let sched_str = sched_canon.to_string_lossy().to_string();
    let worker_str = worker_canon.to_string_lossy().to_string();
    let procs = list_processes(proc_root)?;
    let mut scheduler_pids = Vec::new();
    let mut worker_pids = Vec::new();
    for p in &procs {
        if p.exe_realpath == sched_str {
            scheduler_pids.push(p.pid);
        }
        if p.exe_realpath == worker_str {
            worker_pids.push(p.pid);
        }
    }
    let scheduler_count = scheduler_pids.len();
    let worker_count = worker_pids.len();
    Ok(Liveness {
        scheduler_pids,
        worker_pids,
        scheduler_count,
        worker_count,
    })
}

pub fn cpu_delta(before: &[ProcInfo], after: &[ProcInfo], pid: i64) -> Option<i64> {
    let b = before.iter().find(|p| p.pid == pid)?;
    let a = after.iter().find(|p| p.pid == pid)?;
    if b.cpu_ticks == -1 || a.cpu_ticks == -1 {
        return None;
    }
    Some(a.cpu_ticks - b.cpu_ticks)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProcProbeData {
    pub json: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProcProbe;

impl Organelle for ProcProbe {
    fn name(&self) -> &str {
        "proc-probe"
    }
    fn layer(&self) -> Layer {
        Layer::Global
    }
    fn mutation_class(&self) -> MutationClass {
        MutationClass::ReadOnly
    }
    fn inputs(&self) -> Vec<TypeRef> {
        vec![TypeRef::new(Layer::Global, "Text")]
    }
    fn outputs(&self) -> Vec<TypeRef> {
        vec![TypeRef::new(Layer::Global, "ProcProbe")]
    }
    fn execute(&self, inputs: &[TypedValue]) -> Result<Vec<TypedValue>, OrganelleError> {
        let text = inputs
            .get(0)
            .and_then(|v| v.data.as_str())
            .ok_or_else(|| OrganelleError::ExecutionFailed("expected string".into()))?;
        let parsed: serde_json::Value = serde_json::from_str(text)
            .map_err(|e| OrganelleError::ExecutionFailed(format!("invalid json: {}", e)))?;
        let op = parsed
            .get("op")
            .and_then(|v| v.as_str())
            .ok_or_else(|| OrganelleError::ExecutionFailed("missing op".into()))?;
        let json = match op {
            "liveness" => {
                let proc_root = parsed
                    .get("proc_root")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| OrganelleError::ExecutionFailed("missing proc_root".into()))?;
                let scheduler_binary = parsed
                    .get("scheduler_binary")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| {
                        OrganelleError::ExecutionFailed("missing scheduler_binary".into())
                    })?;
                let worker_binary = parsed
                    .get("worker_binary")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| {
                        OrganelleError::ExecutionFailed("missing worker_binary".into())
                    })?;
                let l = liveness(proc_root, scheduler_binary, worker_binary)
                    .map_err(|e| OrganelleError::ExecutionFailed(e.to_string()))?;
                serde_json::to_string(&l)
                    .map_err(|e| OrganelleError::ExecutionFailed(e.to_string()))?
            }
            "list" => {
                let proc_root = parsed
                    .get("proc_root")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| OrganelleError::ExecutionFailed("missing proc_root".into()))?;
                let procs = list_processes(proc_root)
                    .map_err(|e| OrganelleError::ExecutionFailed(e.to_string()))?;
                serde_json::to_string(&procs)
                    .map_err(|e| OrganelleError::ExecutionFailed(e.to_string()))?
            }
            other => {
                return Err(OrganelleError::ExecutionFailed(format!(
                    "unknown op: {}",
                    other
                )))
            }
        };
        let data = ProcProbeData { json };
        let value = serde_json::to_value(&data)
            .map_err(|e| OrganelleError::ExecutionFailed(e.to_string()))?;
        Ok(vec![TypedValue::new(
            TypeRef::new(Layer::Global, "ProcProbe"),
            value,
        )])
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;
    use std::path::PathBuf;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn unique_root(test_name: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let pid = std::process::id();
        let dir = std::env::temp_dir().join(format!(
            "procprobe_{}_{}_{}",
            test_name, pid, nanos
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn make_dummy_binary(root: &Path, name: &str) -> PathBuf {
        let p = root.join(name);
        fs::write(&p, b"#!/bin/sh\n").unwrap();
        p
    }

    fn make_proc(
        root: &Path,
        pid: i64,
        exe_target: &Path,
        cmdline: &[u8],
        stat_line: &str,
    ) {
        let dir = root.join(pid.to_string());
        fs::create_dir_all(&dir).unwrap();
        symlink(exe_target, dir.join("exe")).unwrap();
        fs::write(dir.join("cmdline"), cmdline).unwrap();
        fs::write(dir.join("stat"), stat_line.as_bytes()).unwrap();
    }

    fn stat_line(pid: i64) -> String {
        format!("{} (my proc (x)) S 1 2 3 4 5 6 7 8 9 10 100 200", pid)
    }

    #[test]
    fn exe_link_matches_scheduler() {
        let root = unique_root("exe_link_matches_scheduler");
        let sched = make_dummy_binary(&root, "scheduler_bin");
        let other = make_dummy_binary(&root, "other_bin");
        make_proc(&root, 100, &sched, b"scheduler\0", &stat_line(100));
        make_proc(&root, 200, &other, b"other\0", &stat_line(200));
        let l = liveness(
            root.to_str().unwrap(),
            sched.to_str().unwrap(),
            other.to_str().unwrap(),
        )
        .unwrap();
        assert_eq!(l.scheduler_pids, vec![100]);
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn exe_link_ignores_cmdline_mention() {
        let root = unique_root("exe_link_ignores_cmdline_mention");
        let sched = make_dummy_binary(&root, "scheduler_bin");
        let worker = make_dummy_binary(&root, "worker_bin");
        let bash = PathBuf::from("/bin/bash");
        let cmdline = format!("grep organelle-factory {}", sched.to_str().unwrap());
        make_proc(&root, 300, &bash, cmdline.as_bytes(), &stat_line(300));
        let l = liveness(
            root.to_str().unwrap(),
            sched.to_str().unwrap(),
            worker.to_str().unwrap(),
        )
        .unwrap();
        assert!(l.scheduler_pids.is_empty());
        assert_eq!(l.scheduler_count, 0);
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn worker_detected() {
        let root = unique_root("worker_detected");
        let sched = make_dummy_binary(&root, "scheduler_bin");
        let worker = make_dummy_binary(&root, "worker_bin");
        make_proc(&root, 400, &worker, b"worker\0", &stat_line(400));
        let l = liveness(
            root.to_str().unwrap(),
            sched.to_str().unwrap(),
            worker.to_str().unwrap(),
        )
        .unwrap();
        assert_eq!(l.worker_pids, vec![400]);
        assert_eq!(l.worker_count, 1);
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn dead_pid_skipped() {
        let root = unique_root("dead_pid_skipped");
        let sched = make_dummy_binary(&root, "scheduler_bin");
        make_proc(&root, 100, &sched, b"scheduler\0", &stat_line(100));
        let dead = root.join("999");
        fs::create_dir_all(&dead).unwrap();
        fs::write(dead.join("cmdline"), b"dead\0").unwrap();
        fs::write(dead.join("stat"), stat_line(999).as_bytes()).unwrap();
        let procs = list_processes(root.to_str().unwrap()).unwrap();
        assert_eq!(procs.len(), 1);
        assert_eq!(procs[0].pid, 100);
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn cpu_ticks_parsed_with_paren_comm() {
        let root = unique_root("cpu_ticks_parsed_with_paren_comm");
        let sched = make_dummy_binary(&root, "scheduler_bin");
        make_proc(&root, 100, &sched, b"scheduler\0", &stat_line(100));
        let procs = list_processes(root.to_str().unwrap()).unwrap();
        assert_eq!(procs.len(), 1);
        assert_eq!(procs[0].cpu_ticks, 300);
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn cpu_delta_computed() {
        let before = vec![ProcInfo {
            pid: 1,
            exe_realpath: "/x".into(),
            cmdline: String::new(),
            cpu_ticks: 300,
        }];
        let after = vec![ProcInfo {
            pid: 1,
            exe_realpath: "/x".into(),
            cmdline: String::new(),
            cpu_ticks: 450,
        }];
        assert_eq!(cpu_delta(&before, &after, 1), Some(150));
        assert_eq!(cpu_delta(&before, &after, 2), None);
        let after_missing = vec![ProcInfo {
            pid: 2,
            exe_realpath: "/y".into(),
            cmdline: String::new(),
            cpu_ticks: 10,
        }];
        assert_eq!(cpu_delta(&before, &after_missing, 1), None);
    }

    #[test]
    fn missing_proc_root_errors() {
        let root = unique_root("missing_proc_root_errors");
        let nonexistent = root.join("does_not_exist");
        let res = list_processes(nonexistent.to_str().unwrap());
        match res {
            Err(ProcError::MissingProcRoot(_)) => {}
            other => panic!("expected MissingProcRoot, got {:?}", other),
        }
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn membrane_smoke() {
        let o = ProcProbe;
        assert_eq!(o.name(), "proc-probe");
        assert!(matches!(o.layer(), Layer::Global));
        assert!(matches!(o.mutation_class(), MutationClass::ReadOnly));
        let ins = o.inputs();
        assert_eq!(ins.len(), 1);
        assert_eq!(ins[0].name, "Text");
        let outs = o.outputs();
        assert_eq!(outs.len(), 1);
        assert_eq!(outs[0].name, "ProcProbe");

        let root = unique_root("membrane_smoke");
        let sched = make_dummy_binary(&root, "scheduler_bin");
        let worker = make_dummy_binary(&root, "worker_bin");
        make_proc(&root, 100, &sched, b"scheduler\0", &stat_line(100));
        let input_json = serde_json::json!({
            "op": "liveness",
            "proc_root": root.to_str().unwrap(),
            "scheduler_binary": sched.to_str().unwrap(),
            "worker_binary": worker.to_str().unwrap(),
        })
        .to_string();
        let input = TypedValue::new(
            TypeRef::new(Layer::Global, "Text"),
            serde_json::json!(input_json),
        );
        let out = o.execute(&[input]).unwrap();
        assert_eq!(out.len(), 1);
        let data: ProcProbeData = serde_json::from_value(out[0].data.clone()).unwrap();
        let l: Liveness = serde_json::from_str(&data.json).unwrap();
        assert_eq!(l.scheduler_count, 1);
        fs::remove_dir_all(&root).unwrap();
    }
}