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

#[derive(Debug, Default, Clone)]
pub struct DescendantTargets {
    #[cfg(unix)]
    pids: HashMap<i32, String>,
    #[cfg(unix)]
    pgids: HashSet<i32>,
}

impl DescendantTargets {
    #[cfg(unix)]
    pub fn merge(&mut self, other: Self) {
        self.pids.extend(other.pids);
        self.pgids.extend(other.pgids);
    }

    #[cfg(not(unix))]
    pub fn merge(&mut self, _other: Self) {}
}

#[cfg(unix)]
#[derive(Default)]
struct Tracked {
    root_start: Option<String>,
    pids: HashMap<i32, String>,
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
        #[cfg(not(unix))]
        let _ = root_pid;
        #[cfg(unix)]
        let pid = root_pid.and_then(|raw| i32::try_from(raw).ok());
        #[cfg(unix)]
        let initial = Tracked {
            root_start: pid.and_then(lookup_pid_start_time),
            ..Tracked::default()
        };
        Self {
            #[cfg(unix)]
            root_pid: pid,
            #[cfg(unix)]
            seen: Mutex::new(initial),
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

    #[cfg(not(unix))]
    pub fn record_now(&self) {}

    #[cfg(unix)]
    pub fn record_now(&self) {
        let Some(root_pid) = self.root_pid else {
            return;
        };
        let table = read_ps_table();
        let self_pgid = current_pgid();
        let mut seen = self.seen.lock().unwrap_or_else(|e| e.into_inner());
        refresh_tracked(&mut seen, root_pid, self_pgid, &table);
    }

    #[cfg(unix)]
    pub async fn prepare_close(self: &Arc<Self>) -> DescendantTargets {
        let tracker = Arc::clone(self);
        let (targets, to_signal) = tokio::task::spawn_blocking(move || tracker.collect_verified())
            .await
            .unwrap_or_default();
        signal_verified(&to_signal, libc::SIGTERM);
        targets
    }

    #[cfg(not(unix))]
    pub async fn prepare_close(self: &std::sync::Arc<Self>) -> DescendantTargets {
        DescendantTargets::default()
    }

    #[cfg(unix)]
    pub fn kill_now(&self) {
        let (_, to_signal) = self.collect_verified();
        signal_verified(&to_signal, libc::SIGKILL);
    }

    #[cfg(not(unix))]
    pub fn kill_now(&self) {}

    #[cfg(unix)]
    fn collect_verified(&self) -> (DescendantTargets, VerifiedSignalSet) {
        let Some(root_pid) = self.root_pid else {
            return Default::default();
        };
        let table = read_ps_table();
        let self_pgid = current_pgid();
        let mut seen = self.seen.lock().unwrap_or_else(|e| e.into_inner());
        refresh_tracked(&mut seen, root_pid, self_pgid, &table);
        let root_pgid = verified_root_pgid(&table, root_pid, seen.root_start.as_deref());
        let targets = DescendantTargets {
            pids: seen.pids.clone(),
            pgids: seen
                .pgids
                .iter()
                .copied()
                .filter(|&pgid| is_killable_pgid(pgid, root_pgid, self_pgid))
                .collect(),
        };
        let signal = verified_signal_set(&targets, &table, root_pid, root_pgid, self_pgid);
        (targets, signal)
    }
}

#[cfg(unix)]
#[derive(Default)]
struct VerifiedSignalSet {
    pids: Vec<i32>,
    pgids: Vec<i32>,
}

#[cfg(unix)]
fn refresh_tracked(seen: &mut Tracked, root_pid: i32, self_pgid: i32, table: &[ProcEntry]) {
    if seen.root_start.is_none() {
        seen.root_start = table
            .iter()
            .find(|e| e.pid == root_pid)
            .map(|e| e.start_time.clone());
    }
    let by_pid: HashMap<i32, &ProcEntry> = table.iter().map(|e| (e.pid, e)).collect();
    seen.pids
        .retain(|pid, start| by_pid.get(pid).is_some_and(|e| &e.start_time == start));
    let seeds = verified_bfs_seeds(seen, root_pid, &by_pid);
    let root_pgid = verified_root_pgid(table, root_pid, seen.root_start.as_deref());
    let live = collect_descendants_from_seeds(&seeds, root_pid, root_pgid, self_pgid, table);
    seen.pids.extend(live.pids);
    seen.pgids.extend(live.pgids);
    seen.pgids
        .retain(|&pgid| pgid_has_verified_member(pgid, &seen.pids, table));
}

#[cfg(unix)]
fn verified_bfs_seeds(
    seen: &Tracked,
    root_pid: i32,
    by_pid: &HashMap<i32, &ProcEntry>,
) -> Vec<i32> {
    let mut seeds = Vec::with_capacity(seen.pids.len() + 1);
    let root_matches = match (&seen.root_start, by_pid.get(&root_pid)) {
        (Some(expected), Some(entry)) => entry.start_time == *expected,
        _ => false,
    };
    if root_matches {
        seeds.push(root_pid);
    }
    seeds.extend(seen.pids.keys().copied());
    seeds
}

#[cfg(unix)]
fn pgid_has_verified_member(
    pgid: i32,
    verified_pids: &HashMap<i32, String>,
    table: &[ProcEntry],
) -> bool {
    let leader_recycled = table.iter().any(|entry| {
        entry.pid == pgid
            && verified_pids
                .get(&pgid)
                .is_some_and(|expected| entry.start_time != *expected)
    });
    if leader_recycled {
        return false;
    }
    table.iter().any(|entry| {
        entry.pgid == pgid
            && verified_pids
                .get(&entry.pid)
                .is_some_and(|expected| entry.start_time == *expected)
    })
}

#[cfg(unix)]
fn verified_signal_set(
    targets: &DescendantTargets,
    table: &[ProcEntry],
    root_pid: i32,
    root_pgid: i32,
    self_pgid: i32,
) -> VerifiedSignalSet {
    let self_pid = current_pid();
    let by_pid: HashMap<i32, &ProcEntry> = table.iter().map(|e| (e.pid, e)).collect();
    let pids = targets
        .pids
        .iter()
        .filter(|&(&pid, start)| {
            pid > 1
                && pid != root_pid
                && pid != self_pid
                && by_pid.get(&pid).is_some_and(|e| &e.start_time == start)
        })
        .map(|(&pid, _)| pid)
        .collect();
    let pgids = targets
        .pgids
        .iter()
        .copied()
        .filter(|&pgid| {
            is_killable_pgid(pgid, root_pgid, self_pgid)
                && pgid_has_verified_member(pgid, &targets.pids, table)
        })
        .collect();
    VerifiedSignalSet { pids, pgids }
}

#[cfg(unix)]
async fn poll_until_gone(targets: &DescendantTargets, self_pgid: i32, steps: usize) -> bool {
    for _ in 0..steps {
        if !has_verified_alive(targets, self_pgid) {
            return true;
        }
        tokio::time::sleep(REAP_POLL_INTERVAL).await;
    }
    !has_verified_alive(targets, self_pgid)
}

#[cfg(unix)]
fn has_verified_alive(targets: &DescendantTargets, self_pgid: i32) -> bool {
    let table = read_ps_table();
    let active = verified_signal_set(targets, &table, 0, 0, self_pgid);
    !active.pids.is_empty() || !active.pgids.is_empty()
}

#[cfg(unix)]
pub async fn finish_reap(targets: DescendantTargets) {
    if targets.pids.is_empty() && targets.pgids.is_empty() {
        return;
    }
    let self_pgid = current_pgid();
    if poll_until_gone(&targets, self_pgid, REAP_GRACE_STEPS).await {
        return;
    }
    let table = read_ps_table();
    let active = verified_signal_set(&targets, &table, 0, 0, self_pgid);
    signal_verified(&active, libc::SIGKILL);
    let _ = poll_until_gone(&targets, self_pgid, 4).await;
}

#[cfg(not(unix))]
pub async fn finish_reap(_targets: DescendantTargets) {}

#[cfg(unix)]
#[derive(Debug, Clone, PartialEq, Eq)]
struct ProcEntry {
    pid: i32,
    ppid: i32,
    pgid: i32,
    start_time: String,
}

#[cfg(unix)]
fn lookup_pid_start_time(pid: i32) -> Option<String> {
    let output = Command::new("ps")
        .args(["-o", "lstart=", "-p", &pid.to_string()])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let trimmed = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    (!trimmed.is_empty()).then_some(trimmed)
}

#[cfg(unix)]
fn read_ps_table() -> Vec<ProcEntry> {
    let Ok(output) = Command::new("ps")
        .args(["-axo", "pid=,ppid=,pgid=,lstart="])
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
    text.lines().filter_map(parse_ps_line).collect()
}

#[cfg(unix)]
fn parse_ps_line(line: &str) -> Option<ProcEntry> {
    let trimmed = line.trim_start();
    let (pid_raw, rest) = split_ws_once(trimmed)?;
    let (ppid_raw, rest) = split_ws_once(rest)?;
    let (pgid_raw, start_raw) = split_ws_once(rest)?;
    let pid = pid_raw.parse::<i32>().ok()?;
    let ppid = ppid_raw.parse::<i32>().ok()?;
    let pgid = pgid_raw.parse::<i32>().ok()?;
    let start_time = start_raw.trim();
    (pid > 1 && !start_time.is_empty()).then(|| ProcEntry {
        pid,
        ppid,
        pgid,
        start_time: start_time.to_owned(),
    })
}

#[cfg(unix)]
fn split_ws_once(input: &str) -> Option<(&str, &str)> {
    let trimmed = input.trim_start();
    let end = trimmed.find(char::is_whitespace)?;
    Some((&trimmed[..end], trimmed[end..].trim_start()))
}

#[cfg(unix)]
fn verified_root_pgid(table: &[ProcEntry], root_pid: i32, root_start: Option<&str>) -> i32 {
    table
        .iter()
        .find(|entry| entry.pid == root_pid && root_start.is_none_or(|s| entry.start_time == s))
        .map(|entry| entry.pgid)
        .unwrap_or(root_pid)
}

#[cfg(unix)]
fn is_killable_pgid(pgid: i32, root_pgid: i32, self_pgid: i32) -> bool {
    pgid > 1 && pgid != root_pgid && pgid != self_pgid
}

#[cfg(unix)]
fn record_descendant_entry(
    entry: &ProcEntry,
    root_pgid: i32,
    self_pgid: i32,
    pids: &mut HashMap<i32, String>,
    pgids: &mut HashSet<i32>,
) {
    pids.insert(entry.pid, entry.start_time.clone());
    if is_killable_pgid(entry.pgid, root_pgid, self_pgid) {
        pgids.insert(entry.pgid);
    }
}

#[cfg(unix)]
fn collect_descendants_from_seeds(
    seeds: &[i32],
    root_pid: i32,
    root_pgid: i32,
    self_pgid: i32,
    table: &[ProcEntry],
) -> DescendantTargets {
    let mut children: HashMap<i32, Vec<&ProcEntry>> = HashMap::new();
    for entry in table {
        children.entry(entry.ppid).or_default().push(entry);
    }
    let by_pid: HashMap<i32, &ProcEntry> = table.iter().map(|e| (e.pid, e)).collect();
    let mut queue: VecDeque<i32> = seeds.iter().copied().collect();
    let mut visited: HashSet<i32> = seeds.iter().copied().collect();
    let mut pids = HashMap::new();
    let mut pgids = HashSet::new();
    for entry in seeds
        .iter()
        .filter(|&&s| s != root_pid)
        .filter_map(|s| by_pid.get(s).copied())
    {
        record_descendant_entry(entry, root_pgid, self_pgid, &mut pids, &mut pgids);
    }
    while let Some(parent) = queue.pop_front() {
        for &child in children.get(&parent).into_iter().flatten() {
            if visited.insert(child.pid) {
                record_descendant_entry(child, root_pgid, self_pgid, &mut pids, &mut pgids);
                queue.push_back(child.pid);
            }
        }
    }
    DescendantTargets { pids, pgids }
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
fn signal_verified(targets: &VerifiedSignalSet, sig: libc::c_int) {
    for &pgid in &targets.pgids {
        // SAFETY: pgid is verified > 1, distinct from our group, and holds a verified member.
        unsafe {
            libc::kill(-pgid, sig);
        }
    }
    for &pid in &targets.pids {
        // SAFETY: pid is verified > 1, distinct from our process, with matching start_time.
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
  100   1 100 Thu Nov 26 12:00:00 2026
  200 100 200 Thu Nov 26 12:00:01 2026
  201 200 200 Thu Nov 26 12:00:02 2026
  202 200 202 Thu Nov 26 12:00:02 2026
  203 202 202 Thu Nov 26 12:00:03 2026
  204 203 300 Thu Nov 26 12:00:04 2026
  205 100 100 Thu Nov 26 12:00:05 2026
  206 200 100 Thu Nov 26 12:00:06 2026
";
        let table = parse_ps_table(raw);
        let targets = collect_descendants_from_seeds(&[200], 200, 200, 100, &table);
        let mut pids: Vec<i32> = targets.pids.keys().copied().collect();
        let mut pgids: Vec<i32> = targets.pgids.into_iter().collect();
        pids.sort_unstable();
        pgids.sort_unstable();
        assert_eq!(pids, vec![201, 202, 203, 204, 206]);
        assert_eq!(pgids, vec![202, 300]);
    }

    #[test]
    fn evicts_recycled_pids_and_pgids_while_retaining_reparented_verified_descendants() {
        let initial = parse_ps_table(
            "\
  100   1 100 Thu Nov 26 12:00:00 2026
  200 100 200 Thu Nov 26 12:00:01 2026
  500 200 500 Thu Nov 26 12:00:02 2026
  600 200 600 Thu Nov 26 12:00:02 2026
  601 600 600 Thu Nov 26 12:00:03 2026
",
        );
        let mut seen = Tracked {
            root_start: Some("Thu Nov 26 12:00:01 2026".into()),
            ..Tracked::default()
        };
        refresh_tracked(&mut seen, 200, 100, &initial);
        assert!(seen.pids.contains_key(&500));
        assert!(seen.pgids.contains(&500));
        assert!(seen.pgids.contains(&600));

        let later = parse_ps_table(
            "\
  100   1 100 Thu Nov 26 12:00:00 2026
  200   1 200 Thu Nov 26 12:05:00 2026
  299 200 299 Thu Nov 26 12:05:01 2026
  500   1 500 Thu Nov 26 12:05:00 2026
  501 500 500 Thu Nov 26 12:05:01 2026
  601   1 600 Thu Nov 26 12:00:03 2026
  602 601 700 Thu Nov 26 12:05:02 2026
",
        );
        refresh_tracked(&mut seen, 200, 100, &later);
        assert!(!seen.pids.contains_key(&500));
        assert!(!seen.pids.contains_key(&501));
        assert!(!seen.pids.contains_key(&299));
        assert!(!seen.pgids.contains(&500));
        assert!(!seen.pgids.contains(&299));

        let targets = DescendantTargets {
            pids: seen.pids.clone(),
            pgids: seen.pgids.clone(),
        };
        let verified = verified_signal_set(&targets, &later, 200, 200, 100);
        let mut pids = verified.pids;
        let mut pgids = verified.pgids;
        pids.sort_unstable();
        pgids.sort_unstable();
        assert_eq!(pids, vec![601, 602]);
        assert_eq!(pgids, vec![600, 700]);
    }
}
