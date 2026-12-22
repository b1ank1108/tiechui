//! Invariants for the app-server session lifecycle model checker.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Weak};

use tiechui_protocol::ThreadId;
use tiechui_session::SessionStore;
use tokio_util::sync::CancellationToken;

use crate::app_server::{Live, Server, lock};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum InvariantId {
    SingleLiveInstance,
    ExactlyOneReply,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct InvariantViolation {
    pub(super) id: InvariantId,
    pub(super) step: usize,
    pub(super) message: String,
    pub(super) detail: String,
}

#[derive(Debug, Clone)]
pub(super) struct TrackedRequest {
    pub(super) client_slot: usize,
    pub(super) client_id: u64,
    pub(super) req_id: i64,
    pub(super) method: String,
    pub(super) completed_future: bool,
    pub(super) replies: usize,
}

struct ObservedLive {
    ptr: usize,
    weak: Weak<Live>,
    thread_id: ThreadId,
    path: PathBuf,
    shutdown: CancellationToken,
}

impl ObservedLive {
    fn is_alive(&self) -> bool {
        if self.shutdown.is_cancelled() {
            return false;
        }
        let Some(live) = self.weak.upgrade() else {
            return false;
        };
        let pump_finished = lock(&live.pump)
            .as_ref()
            .is_some_and(tokio::task::JoinHandle::is_finished);
        !pump_finished
    }
}

pub(super) struct ModelObserver {
    requests: HashMap<(u64, i64), TrackedRequest>,
    observed_lives: HashMap<usize, ObservedLive>,
    snapshot_path_threads: HashMap<PathBuf, ThreadId>,
    known_paths: HashSet<PathBuf>,
    seen_keys: HashSet<(InvariantId, String)>,
    pub(super) violations: Vec<InvariantViolation>,
}

impl ModelObserver {
    pub(super) fn new() -> Self {
        Self {
            requests: HashMap::new(),
            observed_lives: HashMap::new(),
            snapshot_path_threads: HashMap::new(),
            known_paths: HashSet::new(),
            seen_keys: HashSet::new(),
            violations: Vec::new(),
        }
    }

    pub(super) fn record_request_sent(
        &mut self,
        client_slot: usize,
        client_id: u64,
        req_id: i64,
        method: &str,
    ) {
        self.requests.insert(
            (client_id, req_id),
            TrackedRequest {
                client_slot,
                client_id,
                req_id,
                method: method.to_owned(),
                completed_future: false,
                replies: 0,
            },
        );
    }

    pub(super) fn record_request_future_done(&mut self, client_id: u64, req_id: i64) {
        if let Some(req) = self.requests.get_mut(&(client_id, req_id)) {
            req.completed_future = true;
        }
    }

    pub(super) fn record_reply_received(
        &mut self,
        step: usize,
        client_id: u64,
        req_id: i64,
        has_result: bool,
        has_error: bool,
    ) {
        if has_result == has_error {
            self.record(
                InvariantId::ExactlyOneReply,
                step,
                "malformed JSON-RPC reply missing exclusive result/error",
                format!(
                    "client_id={client_id} req_id={req_id} result={has_result} error={has_error}"
                ),
            );
        }
        let Some(req) = self.requests.get_mut(&(client_id, req_id)) else {
            self.record(
                InvariantId::ExactlyOneReply,
                step,
                "received reply for unknown request",
                format!("client_id={client_id} req_id={req_id}"),
            );
            return;
        };
        req.replies += 1;
        if req.replies > 1 {
            let detail = format!(
                "client=C{} (id={}) req_id={} method={} replies={}",
                req.client_slot, req.client_id, req.req_id, req.method, req.replies
            );
            self.record(
                InvariantId::ExactlyOneReply,
                step,
                "request received multiple replies",
                detail,
            );
        }
    }

    pub(super) fn record_snapshot_identity(
        &mut self,
        step: usize,
        path: &Path,
        thread_id: &ThreadId,
    ) {
        let norm = normalize_path(path);
        self.known_paths.insert(norm.clone());
        if let Some(prev) = self.snapshot_path_threads.get(&norm) {
            if prev != thread_id {
                self.record(
                    InvariantId::SingleLiveInstance,
                    step,
                    "snapshots for same path reported conflicting thread_id",
                    format!(
                        "path={} prev={} next={}",
                        norm.display(),
                        prev.0,
                        thread_id.0
                    ),
                );
            }
        } else {
            self.snapshot_path_threads.insert(norm, thread_id.clone());
        }
    }

    pub(super) fn check_step(&mut self, step: usize, server: &Server) {
        self.observe_server_sessions(step, server);
        self.check_single_live_instance(step);
        self.check_completed_requests(step, server);
    }

    pub(super) fn check_final(&mut self, step: usize, server: &Server, in_flight_remaining: usize) {
        self.check_step(step, server);
        self.check_session_files_valid(step);
        if in_flight_remaining > 0 {
            self.record(
                InvariantId::ExactlyOneReply,
                step,
                "in-flight requests failed to settle before drain limit",
                format!("remaining={in_flight_remaining}"),
            );
        }
        let mut incomplete: Vec<String> = self
            .requests
            .values()
            .filter(|req| req.replies != 1)
            .map(|req| {
                format!(
                    "C{}(id={})#{} {} replies={} done={}",
                    req.client_slot,
                    req.client_id,
                    req.req_id,
                    req.method,
                    req.replies,
                    req.completed_future
                )
            })
            .collect();
        incomplete.sort();
        for detail in incomplete {
            self.record(
                InvariantId::ExactlyOneReply,
                step,
                "request did not receive exactly one reply",
                detail,
            );
        }
    }

    fn observe_server_sessions(&mut self, step: usize, server: &Server) {
        let sessions = lock(&server.sessions);
        let mut by_path: HashMap<PathBuf, Vec<ThreadId>> = HashMap::new();
        for (thread_id, live) in sessions.iter() {
            if &live.thread_id != thread_id {
                self.record(
                    InvariantId::SingleLiveInstance,
                    step,
                    "session map key mismatches live.thread_id",
                    format!("key={} live={}", thread_id.0, live.thread_id.0),
                );
            }
            let norm = normalize_path(&live.path);
            self.known_paths.insert(norm.clone());
            by_path
                .entry(norm.clone())
                .or_default()
                .push(thread_id.clone());
            let ptr = Arc::as_ptr(live) as usize;
            self.observed_lives
                .entry(ptr)
                .or_insert_with(|| ObservedLive {
                    ptr,
                    weak: Arc::downgrade(live),
                    thread_id: live.thread_id.clone(),
                    path: norm,
                    shutdown: live.shutdown.clone(),
                });
        }
        for (path, ids) in by_path {
            if ids.len() > 1 {
                let joined: Vec<&str> = ids.iter().map(|id| id.0.as_str()).collect();
                self.record(
                    InvariantId::SingleLiveInstance,
                    step,
                    "multiple server.sessions entries share the same session path",
                    format!("path={} threads={}", path.display(), joined.join(",")),
                );
            }
        }
    }

    fn check_single_live_instance(&mut self, step: usize) {
        let mut by_thread: HashMap<ThreadId, Vec<usize>> = HashMap::new();
        let mut by_path: HashMap<PathBuf, Vec<usize>> = HashMap::new();
        for obs in self.observed_lives.values() {
            if obs.is_alive() {
                by_thread
                    .entry(obs.thread_id.clone())
                    .or_default()
                    .push(obs.ptr);
                by_path.entry(obs.path.clone()).or_default().push(obs.ptr);
            }
        }
        for (thread_id, ptrs) in by_thread {
            if ptrs.len() > 1 {
                self.record(
                    InvariantId::SingleLiveInstance,
                    step,
                    "multiple live instances simultaneously active for same thread_id",
                    format!("thread_id={} live_count={}", thread_id.0, ptrs.len()),
                );
            }
        }
        for (path, ptrs) in by_path {
            if ptrs.len() > 1 {
                self.record(
                    InvariantId::SingleLiveInstance,
                    step,
                    "multiple live instances simultaneously active for same path",
                    format!("path={} live_count={}", path.display(), ptrs.len()),
                );
            }
        }
    }

    fn check_completed_requests(&mut self, step: usize, server: &Server) {
        let connected = lock(&server.clients);
        let mut missing = Vec::new();
        for req in self.requests.values() {
            if req.completed_future && req.replies == 0 && connected.contains_key(&req.client_id) {
                missing.push(format!(
                    "C{}(id={})#{} {}",
                    req.client_slot, req.client_id, req.req_id, req.method
                ));
            }
        }
        drop(connected);
        missing.sort();
        for detail in missing {
            self.record(
                InvariantId::ExactlyOneReply,
                step,
                "completed request produced no reply for connected client",
                detail,
            );
        }
    }

    fn check_session_files_valid(&mut self, step: usize) {
        let cancel = CancellationToken::new();
        let mut paths: Vec<PathBuf> = self.known_paths.iter().cloned().collect();
        paths.sort();
        for path in paths {
            if !path.exists() {
                continue;
            }
            if let Err(err) = SessionStore::open_read_only(&path, &cancel) {
                self.record(
                    InvariantId::SingleLiveInstance,
                    step,
                    "session file on disk is unreadable or corrupted",
                    format!("path={} error={err}", path.display()),
                );
            }
        }
    }

    fn record(&mut self, id: InvariantId, step: usize, message: &str, detail: String) {
        if self.seen_keys.insert((id, message.to_owned())) {
            self.violations.push(InvariantViolation {
                id,
                step,
                message: message.to_owned(),
                detail,
            });
        }
    }
}

fn normalize_path(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}
