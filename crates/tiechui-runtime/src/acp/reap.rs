//! POSIX fallback cleanup for ACP children that place background commands in separate
//! process groups (outside the ACP process's own group).

#[cfg(unix)]
use std::collections::{HashMap, HashSet, VecDeque};
#[cfg(unix)]
use std::process::Command;
#[cfg(unix)]
use std::sync::{Arc, Mutex};
#[cfg(unix)]
use std::time::Duration;

#[cfg(unix)]
const REAP_POLL_INTERVAL: Duration = Duration::from_millis(25);
#[cfg(unix)]
const REAP_GRACE_STEPS: usize = 12;

#[derive(Debug, Default)]
pub struct DescendantTargets {
    #[cfg(unix)]
    pids: Vec<i32>,
    #[cfg(unix)]
    pgids: Vec<i32>,
}

#[cfg(unix)]
#[derive(Default)]
struct Tracked {
    pids: HashSet<i32>,
    pgids: HashSet<i32>,
}

pub struct DescendantTracker {
    #[cfg(unix)]
    root_pid: Option<i32>,
    #[cfg(unix)]
    seen: Mutex<Tracked>,
}

impl DescendantTracker {
    pub fn new(root_pid: Option<u32>) -> Self {
        Self {
            #[cfg(unix)]
            root_pid: root_pid.and_then(|pid| i32::try_from(pid).ok()),
            #[cfg(unix)]
            seen: Mutex::default(),
        }
    }

    #[cfg(unix)]
    pub fn record_async(self: &Arc<Self>) {
        if self.root_pid.is_none() {
            return;
        }
        let tracker = Arc::clone(self);
        tokio::task::spawn_blocking(move || {
            tracker.record_now();
        });
    }

    #[cfg(not(unix))]
    pub fn record_async(self: &std::sync::Arc<Self>) {}

    #[cfg(unix)]
    pub fn record_now(&self) {
        let Some(root_pid) = self.root_pid else {
            return;
        };
        let table = read_ps_table();
        let self_pgid = current_pgid();
        let live = collect_descendants(root_pid, self_pgid, &table);
        let mut seen = self.seen.lock().unwrap_or_else(|e| e.into_inner());
        seen.pids.retain(|&pid| pid_alive(pid));
        seen.pgids.retain(|&pgid| pgid_alive(pgid));
        seen.pids.extend(live.pids);
        seen.pgids.extend(live.pgids);
    }

    #[cfg(unix)]
    pub async fn prepare_close(self: &Arc<Self>) -> DescendantTargets {
        let tracker = Arc::clone(self);
        let targets = tokio::task::spawn_blocking(move || tracker.collect_live())
            .await
            .unwrap_or_default();
        signal_targets(&targets, libc::SIGTERM);
        targets
    }

    #[cfg(not(unix))]
    pub async fn prepare_close(self: &std::sync::Arc<Self>) -> DescendantTargets {
        DescendantTargets::default()
    }

    #[cfg(unix)]
    pub fn kill_now(&self) {
        let targets = self.collect_live();
        signal_targets(&targets, libc::SIGKILL);
    }

    #[cfg(not(unix))]
    pub fn kill_now(&self) {}

    #[cfg(unix)]
    fn collect_live(&self) -> DescendantTargets {
        let Some(root_pid) = self.root_pid else {
            return DescendantTargets::default();
        };
        let table = read_ps_table();
        let self_pgid = current_pgid();
        let root_pgid = root_pgid_in(&table, root_pid);
        let live = collect_descendants(root_pid, self_pgid, &table);
        let mut seen = self.seen.lock().unwrap_or_else(|e| e.into_inner());
        merge_seen_targets(live, &mut seen, root_pid, root_pgid, self_pgid)
    }
}

#[cfg(unix)]
fn merge_seen_targets(
    live: DescendantTargets,
    seen: &mut Tracked,
    root_pid: i32,
    root_pgid: i32,
    self_pgid: i32,
) -> DescendantTargets {
    let self_pid = current_pid();
    let mut pids: HashSet<i32> = live.pids.into_iter().collect();
    let mut pgids: HashSet<i32> = live.pgids.into_iter().collect();
    pids.extend(
        seen.pids
            .drain()
            .filter(|&pid| pid > 1 && pid != root_pid && pid != self_pid && pid_alive(pid)),
    );
    pgids.extend(
        seen.pgids
            .drain()
            .filter(|&pgid| is_killable_pgid(pgid, root_pgid, self_pgid) && pgid_alive(pgid)),
    );
    DescendantTargets {
        pids: pids.into_iter().collect(),
        pgids: pgids.into_iter().collect(),
    }
}

#[cfg(unix)]
pub async fn finish_reap(targets: DescendantTargets) {
    if targets.pids.is_empty() && targets.pgids.is_empty() {
        return;
    }
    for _ in 0..REAP_GRACE_STEPS {
        if !any_alive(&targets) {
            return;
        }
        tokio::time::sleep(REAP_POLL_INTERVAL).await;
    }
    signal_targets(&targets, libc::SIGKILL);
    for _ in 0..4 {
        if !any_alive(&targets) {
            return;
        }
        tokio::time::sleep(REAP_POLL_INTERVAL).await;
    }
}

#[cfg(not(unix))]
pub async fn finish_reap(_targets: DescendantTargets) {}

#[cfg(unix)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ProcEntry {
    pid: i32,
    ppid: i32,
    pgid: i32,
}

#[cfg(unix)]
fn read_ps_table() -> Vec<ProcEntry> {
    let Ok(output) = Command::new("ps")
        .args(["-axo", "pid=,ppid=,pgid="])
        .output()
    else {
        return Vec::new();
    };
    if !output.status.success() {
        return Vec::new();
    }
    parse_ps_table(&String::from_utf8_lossy(&output.stdout))
}

#[cfg(unix)]
fn parse_ps_table(text: &str) -> Vec<ProcEntry> {
    text.lines()
        .filter_map(|line| {
            let mut cols = line.split_whitespace();
            let pid = cols.next()?.parse::<i32>().ok()?;
            let ppid = cols.next()?.parse::<i32>().ok()?;
            let pgid = cols.next()?.parse::<i32>().ok()?;
            (pid > 1).then_some(ProcEntry { pid, ppid, pgid })
        })
        .collect()
}

#[cfg(unix)]
fn root_pgid_in(table: &[ProcEntry], root_pid: i32) -> i32 {
    table
        .iter()
        .find(|entry| entry.pid == root_pid)
        .map(|entry| entry.pgid)
        .unwrap_or(root_pid)
}

#[cfg(unix)]
fn is_killable_pgid(pgid: i32, root_pgid: i32, self_pgid: i32) -> bool {
    pgid > 1 && pgid != root_pgid && pgid != self_pgid
}

#[cfg(unix)]
fn collect_descendants(root_pid: i32, self_pgid: i32, table: &[ProcEntry]) -> DescendantTargets {
    let root_pgid = root_pgid_in(table, root_pid);
    let mut children: HashMap<i32, Vec<ProcEntry>> = HashMap::new();
    for &entry in table {
        children.entry(entry.ppid).or_default().push(entry);
    }
    let mut queue = VecDeque::from([root_pid]);
    let mut visited = HashSet::from([root_pid]);
    let mut pids = Vec::new();
    let mut pgids = HashSet::new();
    while let Some(parent) = queue.pop_front() {
        let Some(direct) = children.get(&parent) else {
            continue;
        };
        for &child in direct {
            if !visited.insert(child.pid) {
                continue;
            }
            pids.push(child.pid);
            if is_killable_pgid(child.pgid, root_pgid, self_pgid) {
                pgids.insert(child.pgid);
            }
            queue.push_back(child.pid);
        }
    }
    DescendantTargets {
        pids,
        pgids: pgids.into_iter().collect(),
    }
}

#[cfg(unix)]
fn current_pid() -> i32 {
    // SAFETY: getpid has no preconditions.
    unsafe { libc::getpid() }
}

#[cfg(unix)]
fn current_pgid() -> i32 {
    // SAFETY: getpgrp has no preconditions.
    unsafe { libc::getpgrp() }
}

#[cfg(unix)]
fn pid_alive(pid: i32) -> bool {
    // SAFETY: signal 0 only checks process existence.
    unsafe { libc::kill(pid, 0) == 0 }
}

#[cfg(unix)]
fn pgid_alive(pgid: i32) -> bool {
    // SAFETY: negative pid with signal 0 checks whether any member of the group exists.
    unsafe { libc::kill(-pgid, 0) == 0 }
}

#[cfg(unix)]
fn any_alive(targets: &DescendantTargets) -> bool {
    targets.pgids.iter().any(|&pgid| pgid_alive(pgid))
        || targets.pids.iter().any(|&pid| pid_alive(pid))
}

#[cfg(unix)]
fn signal_targets(targets: &DescendantTargets, sig: libc::c_int) {
    for &pgid in &targets.pgids {
        // SAFETY: pgid is verified > 1 and distinct from our own process group.
        unsafe {
            libc::kill(-pgid, sig);
        }
    }
    for &pid in &targets.pids {
        // SAFETY: pid is verified > 1 and distinct from our own process.
        unsafe {
            libc::kill(pid, sig);
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn collects_detached_and_nested_descendants_without_touching_self_or_root_group() {
        let raw = "\
  100   1 100
  200 100 200
  201 200 200
  202 200 202
  203 202 202
  204 203 300
  205 100 100
  206 200 100
";
        let table = parse_ps_table(raw);
        let targets = collect_descendants(200, 100, &table);
        let mut pids = targets.pids;
        let mut pgids = targets.pgids;
        pids.sort_unstable();
        pgids.sort_unstable();
        assert_eq!(pids, vec![201, 202, 203, 204, 206]);
        assert_eq!(pgids, vec![202, 300]);
    }
}
