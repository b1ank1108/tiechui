//! Invariants for the app-server session lifecycle model checker.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Weak};

use serde::{Deserialize, Serialize};
use tiechui_core::SessionProjection;
use tiechui_model::Role;
use tiechui_protocol::app::{ResumeMode, SessionClosed, SessionEvent, SessionResync, Snapshot};
use tiechui_protocol::{Event, EventKind, Item, KnownItem, MessageId, SessionEpoch, ThreadId};
use tiechui_session::{EntryKind, SessionStore};
use tokio_util::sync::CancellationToken;

use super::actions::SubmitOpKind;
use crate::app_server::{Live, Server, is_session_busy_or_waiting, lock};

pub(super) const INJECTED_OPEN_FAILURE_MARKER: &str = "injected fake open failure";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub(super) enum InvariantId {
    SingleLiveInstance,
    ExactlyOneReply,
    SessionFileIntegrity,
    UnexpectedErrorReply,
    GroupTurnOpensSession,
    OpenSessionStaysRegistered,
    ClosedSessionEnds,
    NoStaleSessionClosed,
    LeasesAndReservationsZero,
    NoOldInstanceEvents,
    SnapshotDeltaEquivalence,
    MessageIdAtMostOnce,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct InvariantViolation {
    pub(super) id: InvariantId,
    pub(super) step: usize,
    pub(super) message: String,
    pub(super) detail: String,
}

#[derive(Debug, Clone)]
pub(super) enum RequestKind {
    OpenNew,
    OpenPath {
        path: PathBuf,
        thread_id: Option<ThreadId>,
        resume: Option<(String, u64)>,
        bad_model: bool,
    },
    Close {
        thread_id: ThreadId,
        keep_running: bool,
    },
    Submit {
        thread_id: ThreadId,
        op: SubmitOpKind,
    },
    Reload {
        thread_id: ThreadId,
    },
    Snapshot {
        thread_id: ThreadId,
    },
    GroupSend {
        seat_id: String,
        thread_id: Option<ThreadId>,
    },
    GroupOpenSeat {
        source_seat_id: Option<String>,
        source_thread_id: Option<ThreadId>,
        requested_count: usize,
    },
    GroupReleaseSeat {
        seat_id: String,
        thread_id: Option<ThreadId>,
    },
    GroupKeepSeat {
        seat_id: String,
    },
    GroupSetModel {
        seat_id: String,
    },
}

impl RequestKind {
    fn target_thread(&self) -> Option<&ThreadId> {
        match self {
            Self::OpenPath { thread_id, .. }
            | Self::GroupSend { thread_id, .. }
            | Self::GroupReleaseSeat { thread_id, .. } => thread_id.as_ref(),
            Self::Close { thread_id, .. }
            | Self::Submit { thread_id, .. }
            | Self::Reload { thread_id }
            | Self::Snapshot { thread_id } => Some(thread_id),
            Self::GroupOpenSeat {
                source_thread_id, ..
            } => source_thread_id.as_ref(),
            Self::OpenNew | Self::GroupKeepSeat { .. } | Self::GroupSetModel { .. } => None,
        }
    }

    fn target_seat(&self) -> Option<&str> {
        match self {
            Self::GroupSend { seat_id, .. }
            | Self::GroupReleaseSeat { seat_id, .. }
            | Self::GroupKeepSeat { seat_id }
            | Self::GroupSetModel { seat_id } => Some(seat_id.as_str()),
            Self::GroupOpenSeat { source_seat_id, .. } => source_seat_id.as_deref(),
            _ => None,
        }
    }

    fn is_replace(&self) -> bool {
        matches!(
            self,
            Self::Reload { .. }
                | Self::Submit {
                    op: SubmitOpKind::SwitchRuntime { .. },
                    ..
                }
        )
    }

    fn can_open_runtime(&self) -> bool {
        matches!(
            self,
            Self::OpenNew
                | Self::OpenPath { .. }
                | Self::Reload { .. }
                | Self::Submit {
                    op: SubmitOpKind::SwitchRuntime { .. },
                    ..
                }
                | Self::GroupOpenSeat { .. }
                | Self::GroupSend { .. }
        )
    }
}

#[derive(Debug, Clone, Default)]
pub(super) struct RequestPreconditions {
    pub(super) client_disconnected: bool,
    pub(super) session_unopened_or_closed: bool,
    pub(super) session_reloaded_or_switched: bool,
    pub(super) session_was_busy: bool,
    pub(super) open_failure_injected: bool,
    pub(super) invalid_model_override: bool,
    pub(super) seat_released_or_non_derived: bool,
    pub(super) room_at_capacity: bool,
    pub(super) group_source_busy: bool,
}

#[derive(Debug, Clone)]
pub(super) struct TrackedRequest {
    pub(super) client_slot: usize,
    pub(super) client_id: u64,
    pub(super) req_id: i64,
    pub(super) method: String,
    pub(super) kind: RequestKind,
    pub(super) pre: RequestPreconditions,
    pub(super) closed_after_send: bool,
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
    fn pump_finished(&self) -> bool {
        self.weak.upgrade().is_none_or(|live| {
            lock(&live.pump)
                .as_ref()
                .is_some_and(tokio::task::JoinHandle::is_finished)
        })
    }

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

#[derive(Clone)]
struct ClientStreamState {
    resume_token: String,
    instance_key: String,
    live_ptr: Option<usize>,
    seq: u64,
    last_verified_seq: u64,
    epoch: SessionEpoch,
    proj: SessionProjection,
    synced: bool,
}

pub(super) struct ModelObserver {
    requests: HashMap<(u64, i64), TrackedRequest>,
    observed_lives: HashMap<usize, ObservedLive>,
    snapshot_path_threads: HashMap<PathBuf, ThreadId>,
    known_paths: HashSet<PathBuf>,
    held_sessions: HashSet<(u64, ThreadId)>,
    disconnected_clients: HashSet<u64>,
    client_last_close: HashMap<(u64, ThreadId), i64>,
    client_last_open_ok: HashMap<(u64, ThreadId), i64>,
    closed_sessions: HashSet<ThreadId>,
    close_keep_running: HashMap<ThreadId, bool>,
    observed_thread_proj: HashMap<ThreadId, (u64, SessionProjection)>,
    group_held_threads: HashSet<ThreadId>,
    in_flight_closes: HashMap<ThreadId, usize>,
    in_flight_client_closes: HashMap<(u64, ThreadId), usize>,
    in_flight_replaces: HashMap<ThreadId, usize>,
    released_threads: HashSet<ThreadId>,
    released_seats: HashSet<String>,
    group_active_threads: HashSet<ThreadId>,
    injected_failure_threads: HashSet<ThreadId>,
    client_streams: HashMap<(u64, ThreadId), ClientStreamState>,
    checkpoints: HashMap<(usize, String, u64), SessionProjection>,
    client_delivered_mids: HashMap<(u64, ThreadId), HashSet<MessageId>>,
    seen_keys: HashSet<(InvariantId, String)>,
    pub(super) violations: Vec<InvariantViolation>,
}

pub(super) struct SentRequest<'a> {
    pub(super) client_slot: usize,
    pub(super) client_id: u64,
    pub(super) req_id: i64,
    pub(super) method: &'a str,
    pub(super) kind: RequestKind,
    pub(super) group_active_seats: usize,
    pub(super) seat_is_derived: bool,
    pub(super) open_failure_armed: bool,
}

pub(super) struct ReplyInfo<'a> {
    pub(super) step: usize,
    pub(super) client_id: u64,
    pub(super) req_id: i64,
    pub(super) has_result: bool,
    pub(super) has_error: bool,
    pub(super) error: Option<(i64, &'a str)>,
}

#[derive(Clone, Copy)]
pub(super) struct SnapshotReplyInfo<'a> {
    pub(super) step: usize,
    pub(super) client_slot: usize,
    pub(super) client_id: u64,
    pub(super) req_id: i64,
    pub(super) snap: &'a Snapshot,
}

impl ModelObserver {
    pub(super) fn new() -> Self {
        Self {
            requests: HashMap::new(),
            observed_lives: HashMap::new(),
            snapshot_path_threads: HashMap::new(),
            known_paths: HashSet::new(),
            held_sessions: HashSet::new(),
            disconnected_clients: HashSet::new(),
            client_last_close: HashMap::new(),
            client_last_open_ok: HashMap::new(),
            closed_sessions: HashSet::new(),
            close_keep_running: HashMap::new(),
            observed_thread_proj: HashMap::new(),
            group_held_threads: HashSet::new(),
            in_flight_closes: HashMap::new(),
            in_flight_client_closes: HashMap::new(),
            in_flight_replaces: HashMap::new(),
            released_threads: HashSet::new(),
            released_seats: HashSet::new(),
            group_active_threads: HashSet::new(),
            injected_failure_threads: HashSet::new(),
            client_streams: HashMap::new(),
            checkpoints: HashMap::new(),
            client_delivered_mids: HashMap::new(),
            seen_keys: HashSet::new(),
            violations: Vec::new(),
        }
    }

    pub(super) fn register_known_path(&mut self, path: &Path) {
        self.known_paths.insert(normalize_path(path));
    }

    fn populate_live_thread_preconditions(
        &self,
        tid: &ThreadId,
        kind: &RequestKind,
        server: &Server,
        pre: &mut RequestPreconditions,
    ) {
        let live_opt = lock(&server.sessions)
            .get(tid)
            .filter(|live| !live.shutdown.is_cancelled())
            .cloned();
        let open_and_held =
            live_opt.is_some() && self.held_sessions.iter().any(|(_, held)| held == tid);
        if !matches!(kind, RequestKind::OpenPath { .. }) && !open_and_held {
            pre.session_unopened_or_closed = true;
        }
        if let Some(live) = &live_opt {
            if is_session_busy_or_waiting(live) {
                pre.session_was_busy = true;
            }
            let clients = lock(&live.clients);
            if clients.close_pending && clients.holders.is_empty() {
                pre.session_unopened_or_closed = true;
            }
        }
    }

    fn populate_thread_preconditions(
        &self,
        tid: &ThreadId,
        kind: &RequestKind,
        server: &Server,
        pre: &mut RequestPreconditions,
    ) {
        self.populate_live_thread_preconditions(tid, kind, server, pre);
        if self.group_active_threads.contains(tid) {
            pre.session_was_busy = true;
            pre.group_source_busy = true;
        }
        if self.in_flight_replaces.get(tid).copied().unwrap_or(0) > 0 {
            pre.session_reloaded_or_switched = true;
            pre.session_unopened_or_closed = true;
        }
        if self.in_flight_closes.get(tid).copied().unwrap_or(0) > 0
            || self.released_threads.contains(tid)
        {
            pre.session_unopened_or_closed = true;
        }
    }

    fn record_close_request_sent(&mut self, client_id: u64, req_id: i64, thread_id: &ThreadId) {
        self.client_last_close
            .entry((client_id, thread_id.clone()))
            .and_modify(|cur| *cur = (*cur).max(req_id))
            .or_insert(req_id);
        if self
            .client_last_open_ok
            .get(&(client_id, thread_id.clone()))
            .is_none_or(|&open_id| open_id < req_id)
        {
            self.held_sessions.remove(&(client_id, thread_id.clone()));
        }
        *self.in_flight_closes.entry(thread_id.clone()).or_insert(0) += 1;
        *self
            .in_flight_client_closes
            .entry((client_id, thread_id.clone()))
            .or_insert(0) += 1;
        self.mark_thread_closing(client_id, thread_id);
    }

    fn record_replace_request_sent(&mut self, thread_id: &ThreadId) {
        *self
            .in_flight_replaces
            .entry(thread_id.clone())
            .or_insert(0) += 1;
        self.mark_thread_reloading(thread_id);
    }

    fn record_submit_request_sent(&mut self, thread_id: &ThreadId, op: SubmitOpKind) {
        match op {
            SubmitOpKind::SwitchRuntime { .. } => self.record_replace_request_sent(thread_id),
            SubmitOpKind::UserInputFollowUp | SubmitOpKind::UserInputSteer => {
                self.mark_thread_busy(thread_id);
            }
            SubmitOpKind::InputBlocked(_) | SubmitOpKind::Interrupt => {}
        }
    }

    fn record_group_open_seat_sent(
        &mut self,
        source_thread_id: Option<&ThreadId>,
        group_active_seats: usize,
        requested_count: usize,
        pre: &mut RequestPreconditions,
    ) {
        pre.room_at_capacity = exceeds_room_capacity(group_active_seats, requested_count);
        if let Some(tid) = source_thread_id
            && !self.released_threads.contains(tid)
        {
            self.group_held_threads.insert(tid.clone());
        }
    }

    fn record_group_release_seat_sent(
        &mut self,
        seat_id: &str,
        thread_id: Option<&ThreadId>,
        seat_is_derived: bool,
        pre: &mut RequestPreconditions,
    ) {
        if !seat_is_derived {
            pre.seat_released_or_non_derived = true;
        } else if let Some(tid) = thread_id {
            self.mark_seat_released(seat_id, Some(tid));
        }
    }

    fn record_group_send_sent(&mut self, thread_id: Option<&ThreadId>) {
        if let Some(tid) = thread_id {
            self.group_active_threads.insert(tid.clone());
            if !self.released_threads.contains(tid) {
                self.group_held_threads.insert(tid.clone());
            }
            self.mark_thread_busy(tid);
        }
    }

    fn apply_sent_request_kind(
        &mut self,
        client_id: u64,
        req_id: i64,
        kind: &RequestKind,
        group_active_seats: usize,
        seat_is_derived: bool,
        pre: &mut RequestPreconditions,
    ) {
        match kind {
            RequestKind::OpenPath { path, .. } => {
                self.known_paths.insert(normalize_path(path));
            }
            RequestKind::Close { thread_id, .. } => {
                self.record_close_request_sent(client_id, req_id, thread_id);
            }
            RequestKind::Reload { thread_id } => self.record_replace_request_sent(thread_id),
            RequestKind::Submit { thread_id, op } => {
                self.record_submit_request_sent(thread_id, *op);
            }
            RequestKind::GroupSend { thread_id, .. } => {
                self.record_group_send_sent(thread_id.as_ref());
            }
            RequestKind::GroupOpenSeat {
                source_thread_id,
                requested_count,
                ..
            } => self.record_group_open_seat_sent(
                source_thread_id.as_ref(),
                group_active_seats,
                *requested_count,
                pre,
            ),
            RequestKind::GroupReleaseSeat { seat_id, thread_id } => {
                self.record_group_release_seat_sent(
                    seat_id,
                    thread_id.as_ref(),
                    seat_is_derived,
                    pre,
                );
            }
            RequestKind::GroupKeepSeat { .. } => {
                pre.seat_released_or_non_derived |= !seat_is_derived;
            }
            RequestKind::OpenNew
            | RequestKind::Snapshot { .. }
            | RequestKind::GroupSetModel { .. } => {}
        }
    }

    pub(super) fn record_request_sent(&mut self, sent: SentRequest<'_>, server: &Server) {
        let SentRequest {
            client_slot,
            client_id,
            req_id,
            method,
            kind,
            group_active_seats,
            seat_is_derived,
            open_failure_armed,
        } = sent;
        let mut pre = RequestPreconditions {
            client_disconnected: !lock(&server.clients).contains_key(&client_id),
            open_failure_injected: open_failure_armed && kind.can_open_runtime(),
            invalid_model_override: matches!(
                kind,
                RequestKind::OpenPath {
                    bad_model: true,
                    ..
                }
            ),
            ..Default::default()
        };
        if let Some(tid) = kind.target_thread() {
            self.populate_thread_preconditions(tid, &kind, server, &mut pre);
        }
        if let Some(seat_id) = kind.target_seat()
            && self.released_seats.contains(seat_id)
        {
            pre.seat_released_or_non_derived = true;
        }
        self.apply_sent_request_kind(
            client_id,
            req_id,
            &kind,
            group_active_seats,
            seat_is_derived,
            &mut pre,
        );
        self.requests.insert(
            (client_id, req_id),
            TrackedRequest {
                client_slot,
                client_id,
                req_id,
                method: method.to_owned(),
                kind,
                pre,
                closed_after_send: false,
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

    pub(super) fn record_client_disconnected(&mut self, client_id: u64) {
        self.disconnected_clients.insert(client_id);
        self.held_sessions.retain(|(cid, _)| *cid != client_id);
        self.client_streams.retain(|(cid, _), _| *cid != client_id);
        for req in self.requests.values_mut() {
            if req.replies == 0 {
                if req.client_id == client_id {
                    req.pre.client_disconnected = true;
                }
                if req.kind.target_thread().is_some() {
                    req.pre.session_unopened_or_closed = true;
                }
            }
        }
    }

    pub(super) fn record_open_failure_armed(&mut self) {
        for req in self.requests.values_mut() {
            if req.replies == 0 && req.kind.can_open_runtime() {
                req.pre.open_failure_injected = true;
            }
        }
    }

    pub(super) fn record_open_failure_fired(&mut self) {
        let affected_threads: Vec<ThreadId> = self
            .requests
            .values()
            .filter(|req| req.replies == 0 && req.kind.is_replace())
            .filter_map(|req| req.kind.target_thread().cloned())
            .collect();
        for tid in affected_threads {
            self.injected_failure_threads.insert(tid);
        }
        for req in self.requests.values_mut() {
            if req.replies == 0 && req.kind.can_open_runtime() {
                req.pre.open_failure_injected = true;
            }
        }
    }

    pub(super) fn mark_seat_released(&mut self, seat_id: &str, thread_id: Option<&ThreadId>) {
        self.released_seats.insert(seat_id.to_owned());
        if let Some(tid) = thread_id {
            self.released_threads.insert(tid.clone());
            self.held_sessions.retain(|(_, t)| t != tid);
            self.group_active_threads.remove(tid);
            self.group_held_threads.remove(tid);
            for req in self.requests.values_mut() {
                if req.replies == 0 && req.kind.target_thread() == Some(tid) {
                    req.pre.session_unopened_or_closed = true;
                }
            }
        }
        for req in self.requests.values_mut() {
            if req.replies == 0 && req.kind.target_seat() == Some(seat_id) {
                req.pre.seat_released_or_non_derived = true;
            }
        }
    }

    pub(super) fn set_group_thread_active(&mut self, thread_id: &ThreadId, active: bool) {
        if active {
            self.group_active_threads.insert(thread_id.clone());
            if !self.released_threads.contains(thread_id) {
                self.group_held_threads.insert(thread_id.clone());
            }
            self.mark_thread_busy(thread_id);
        } else {
            self.group_active_threads.remove(thread_id);
        }
    }

    pub(super) fn mark_group_seat_opened(&mut self, thread_id: &ThreadId) {
        if !self.released_threads.contains(thread_id) {
            self.group_held_threads.insert(thread_id.clone());
        }
    }

    pub(super) fn record_group_turn_error(
        &mut self,
        step: usize,
        thread_id: &ThreadId,
        error: &str,
    ) {
        if error.contains(INJECTED_OPEN_FAILURE_MARKER) {
            self.injected_failure_threads.insert(thread_id.clone());
        }
        if error.contains("cannot acquire writer lock") || error.contains("session ended") {
            self.record(
                InvariantId::GroupTurnOpensSession,
                step,
                "group turn could not use its own session",
                format!("thread={} error={error:?}", thread_id.0),
            );
        }
    }

    pub(super) fn mark_group_replacing_thread(&mut self, thread_id: &ThreadId, active: bool) {
        let entry = self
            .in_flight_replaces
            .entry(thread_id.clone())
            .or_insert(0);
        if active {
            *entry += 1;
            self.mark_thread_reloading(thread_id);
        } else {
            *entry = entry.saturating_sub(1);
        }
    }

    fn mark_thread_closing(&mut self, closing_client_id: u64, thread_id: &ThreadId) {
        for req in self.requests.values_mut() {
            if req.replies == 0 && req.kind.target_thread() == Some(thread_id) {
                req.pre.session_unopened_or_closed = true;
                if req.client_id == closing_client_id
                    && matches!(
                        req.kind,
                        RequestKind::OpenPath { .. }
                            | RequestKind::OpenNew
                            | RequestKind::Reload { .. }
                    )
                {
                    req.closed_after_send = true;
                }
            }
        }
    }

    fn mark_thread_reloading(&mut self, thread_id: &ThreadId) {
        for req in self.requests.values_mut() {
            if req.replies == 0 && req.kind.target_thread() == Some(thread_id) {
                req.pre.session_reloaded_or_switched = true;
                req.pre.session_unopened_or_closed = true;
            }
        }
    }

    fn mark_thread_busy(&mut self, thread_id: &ThreadId) {
        for req in self.requests.values_mut() {
            if req.replies == 0 && req.kind.target_thread() == Some(thread_id) {
                req.pre.session_was_busy = true;
                if matches!(req.kind, RequestKind::GroupOpenSeat { .. }) {
                    req.pre.group_source_busy = true;
                }
            }
        }
    }

    fn finish_close_reply(
        &mut self,
        client_id: u64,
        req_id: i64,
        thread_id: &ThreadId,
        keep_running: bool,
        has_result: bool,
    ) {
        if let Some(count) = self.in_flight_closes.get_mut(thread_id) {
            *count = count.saturating_sub(1);
        }
        if let Some(count) = self
            .in_flight_client_closes
            .get_mut(&(client_id, thread_id.clone()))
        {
            *count = count.saturating_sub(1);
        }
        let superseded_by_newer_open = self
            .client_last_open_ok
            .get(&(client_id, thread_id.clone()))
            .is_some_and(|&open_id| open_id > req_id);
        if !superseded_by_newer_open {
            self.held_sessions.remove(&(client_id, thread_id.clone()));
            if has_result {
                self.closed_sessions.insert(thread_id.clone());
                self.close_keep_running
                    .insert(thread_id.clone(), keep_running);
            }
        }
    }

    fn finish_reply_tracking(
        &mut self,
        client_id: u64,
        req_id: i64,
        has_result: bool,
        kind: &RequestKind,
    ) {
        if let RequestKind::Close {
            thread_id,
            keep_running,
        } = kind
        {
            self.finish_close_reply(client_id, req_id, thread_id, *keep_running, has_result);
        }
        if kind.is_replace()
            && let Some(tid) = kind.target_thread()
            && let Some(count) = self.in_flight_replaces.get_mut(tid)
        {
            *count = count.saturating_sub(1);
        }
    }

    pub(super) fn record_reply_received(&mut self, reply: ReplyInfo<'_>, server: &Server) {
        let ReplyInfo {
            step,
            client_id,
            req_id,
            has_result,
            has_error,
            error,
        } = reply;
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
        let is_dup = req.replies > 1;
        let req_clone = req.clone();
        if is_dup {
            let detail = format!(
                "client=C{} (id={}) req_id={} method={} replies={}",
                req_clone.client_slot,
                req_clone.client_id,
                req_clone.req_id,
                req_clone.method,
                req_clone.replies
            );
            self.record(
                InvariantId::ExactlyOneReply,
                step,
                "request received multiple replies",
                detail,
            );
        }
        self.finish_reply_tracking(client_id, req_id, has_result, &req_clone.kind);
        if let Some((code, msg)) = error {
            self.judge_error_reply(step, &req_clone, code, msg, server);
        }
    }

    fn judge_error_reply(
        &mut self,
        step: usize,
        req: &TrackedRequest,
        code: i64,
        msg: &str,
        server: &Server,
    ) {
        if self.is_legitimate_error(req, code, msg, server) {
            return;
        }
        let kind = classify_unexpected_error(req, msg);
        self.record(
            InvariantId::UnexpectedErrorReply,
            step,
            &format!("unexpected error reply for {} ({kind})", req.method),
            format!(
                "C{}(id={})#{} method={} code={} msg={:?} pre={:?}",
                req.client_slot, req.client_id, req.req_id, req.method, code, msg, req.pre
            ),
        );
    }

    fn is_legitimate_error(
        &self,
        req: &TrackedRequest,
        code: i64,
        msg: &str,
        server: &Server,
    ) -> bool {
        if let Some(ok) = is_legitimate_connection_or_open_error(req, code, msg, server) {
            return ok;
        }
        if let Some(ok) = is_legitimate_session_lifecycle_error(req, msg) {
            return ok;
        }
        if let Some(ok) = is_legitimate_session_change_error(req, msg) {
            return ok;
        }
        is_legitimate_group_error(req, code, msg)
    }

    fn record_open_reply_holder(
        &mut self,
        client_id: u64,
        req_id: i64,
        thread_id: &ThreadId,
        req_meta: Option<&TrackedRequest>,
        server: &Server,
    ) {
        let closed_after_own_send = self
            .client_last_close
            .get(&(client_id, thread_id.clone()))
            .is_some_and(|&close_id| close_id >= req_id);
        let is_open_or_reload = req_meta.is_some_and(|req| {
            matches!(
                req.kind,
                RequestKind::OpenNew | RequestKind::OpenPath { .. } | RequestKind::Reload { .. }
            ) && !req.closed_after_send
        });
        if !is_open_or_reload || closed_after_own_send {
            return;
        }
        self.client_last_open_ok
            .entry((client_id, thread_id.clone()))
            .and_modify(|cur| *cur = (*cur).max(req_id))
            .or_insert(req_id);
        self.closed_sessions.remove(thread_id);
        self.close_keep_running.remove(thread_id);
        if !self.released_threads.contains(thread_id)
            && !self.disconnected_clients.contains(&client_id)
            && lock(&server.clients).contains_key(&client_id)
        {
            self.held_sessions.insert((client_id, thread_id.clone()));
            self.injected_failure_threads.remove(thread_id);
        }
    }

    fn record_full_snapshot(
        &mut self,
        info: &SnapshotReplyInfo<'_>,
        resume_token: String,
        instance_key: String,
        live_ptr: Option<usize>,
        snap_epoch: SessionEpoch,
    ) {
        let (step, client_slot, client_id, snap) =
            (info.step, info.client_slot, info.client_id, info.snap);
        let mut fresh_proj = SessionProjection::default();
        for ev in &snap.events {
            fresh_proj.apply(ev);
        }
        if let Some(existing) = self
            .client_streams
            .get(&(client_id, snap.thread_id.clone()))
            && existing.synced
            && existing.instance_key == instance_key
            && existing.seq == snap.seq
        {
            let folded = existing.proj.snapshot();
            if folded != snap.events {
                self.record(
                    InvariantId::SnapshotDeltaEquivalence,
                    step,
                    "folded snapshot plus increments diverged from full snapshot",
                    format!(
                        "C{client_slot} thread={} seq={} folded_len={} full_len={}",
                        snap.thread_id.0,
                        snap.seq,
                        folded.len(),
                        snap.events.len()
                    ),
                );
            }
        }
        self.checkpoints.insert(
            (client_slot, resume_token.clone(), snap.seq),
            fresh_proj.clone(),
        );
        self.update_observed_thread_proj(&snap.thread_id, snap.seq, &fresh_proj);
        self.client_streams.insert(
            (client_id, snap.thread_id.clone()),
            ClientStreamState {
                resume_token,
                instance_key,
                live_ptr,
                seq: snap.seq,
                last_verified_seq: snap.seq,
                epoch: snap_epoch,
                proj: fresh_proj,
                synced: true,
            },
        );
    }

    pub(super) fn record_snapshot_reply(&mut self, info: SnapshotReplyInfo<'_>, server: &Server) {
        let snap_path = PathBuf::from(&info.snap.path);
        self.record_snapshot_identity(info.step, &snap_path, &info.snap.thread_id);
        for ev in &info.snap.events {
            self.check_thread_started_message_ids(info.step, &info.snap.thread_id, ev);
        }

        let live_ptr = lock(&server.sessions)
            .get(&info.snap.thread_id)
            .map(|live| Arc::as_ptr(live) as usize);
        let req_meta = self.requests.get(&(info.client_id, info.req_id)).cloned();
        self.record_open_reply_holder(
            info.client_id,
            info.req_id,
            &info.snap.thread_id,
            req_meta.as_ref(),
            server,
        );

        let resume_token = info.snap.resume_token.clone().unwrap_or_default();
        let instance_key = resume_instance_key(&resume_token);
        let snap_epoch = info
            .snap
            .events
            .last()
            .map_or(SessionEpoch(0), |ev| ev.epoch);

        match info.snap.mode {
            Some(ResumeMode::Delta) => {
                let req_resume = req_meta.as_ref().and_then(|r| match &r.kind {
                    RequestKind::OpenPath { resume, .. } => resume.clone(),
                    RequestKind::OpenNew
                    | RequestKind::Close { .. }
                    | RequestKind::Submit { .. }
                    | RequestKind::Reload { .. }
                    | RequestKind::Snapshot { .. }
                    | RequestKind::GroupSend { .. }
                    | RequestKind::GroupOpenSeat { .. }
                    | RequestKind::GroupReleaseSeat { .. }
                    | RequestKind::GroupKeepSeat { .. }
                    | RequestKind::GroupSetModel { .. } => None,
                });
                self.verify_delta_snapshot(
                    &info,
                    req_resume,
                    (&resume_token, &instance_key, live_ptr),
                    server,
                );
            }
            Some(ResumeMode::Full) | None => {
                self.record_full_snapshot(&info, resume_token, instance_key, live_ptr, snap_epoch);
            }
        }
    }

    fn validate_delta_header(
        &mut self,
        info: &SnapshotReplyInfo<'_>,
        req_resume: Option<(String, u64)>,
        resume_token: &str,
    ) -> Option<(String, u64)> {
        let (step, client_slot, snap) = (info.step, info.client_slot, info.snap);
        let Some((req_token, since_seq)) = req_resume else {
            self.record(
                InvariantId::SnapshotDeltaEquivalence,
                step,
                "server returned delta snapshot without resume cursor",
                format!(
                    "C{client_slot} thread={} seq={}",
                    snap.thread_id.0, snap.seq
                ),
            );
            return None;
        };
        if resume_token != req_token
            || snap.seq < since_seq
            || snap.events.len() as u64 != snap.seq - since_seq
        {
            self.record(
                InvariantId::SnapshotDeltaEquivalence,
                step,
                "delta snapshot token or event count mismatches since_seq..=seq",
                format!(
                    "C{client_slot} thread={} req_token={req_token} got_token={resume_token} since={since_seq} seq={} events={}",
                    snap.thread_id.0,
                    snap.seq,
                    snap.events.len()
                ),
            );
            return None;
        }
        Some((req_token, since_seq))
    }

    fn check_delta_against_live_state(
        &mut self,
        info: &SnapshotReplyInfo<'_>,
        req_token: &str,
        since_seq: u64,
        delta_folded: &[Event],
        server: &Server,
    ) {
        let (step, client_slot, client_id, snap) =
            (info.step, info.client_slot, info.client_id, info.snap);
        if let Some(existing) = self
            .client_streams
            .get(&(client_id, snap.thread_id.clone()))
            && existing.synced
            && existing.resume_token == req_token
            && existing.seq == snap.seq
            && delta_folded != existing.proj.snapshot()
        {
            self.record(
                InvariantId::SnapshotDeltaEquivalence,
                step,
                "delta resume projection diverged from live incremental stream",
                format!(
                    "C{client_slot} thread={} since={since_seq} seq={}",
                    snap.thread_id.0, snap.seq
                ),
            );
        }

        let server_full_at_seq = lock(&server.sessions)
            .get(&snap.thread_id)
            .and_then(|live| {
                let proj = lock(&live.projection);
                (proj.resume_token() == req_token && proj.seq == snap.seq).then(|| proj.snapshot())
            });
        if let Some(full) = server_full_at_seq
            && delta_folded != full
        {
            self.record(
                InvariantId::SnapshotDeltaEquivalence,
                step,
                "base snapshot plus delta events diverged from authoritative full snapshot",
                format!(
                    "C{client_slot} thread={} since={since_seq} seq={} delta_len={} full_len={}",
                    snap.thread_id.0,
                    snap.seq,
                    delta_folded.len(),
                    full.len()
                ),
            );
        }
    }

    fn install_delta_stream(
        &mut self,
        info: &SnapshotReplyInfo<'_>,
        req_token: String,
        instance_key: &str,
        live_ptr: Option<usize>,
        delta_proj: SessionProjection,
    ) {
        let snap = info.snap;
        self.checkpoints.insert(
            (info.client_slot, req_token.clone(), snap.seq),
            delta_proj.clone(),
        );
        self.update_observed_thread_proj(&snap.thread_id, snap.seq, &delta_proj);
        let should_update = self
            .client_streams
            .get(&(info.client_id, snap.thread_id.clone()))
            .is_none_or(|cur| !cur.synced || cur.resume_token != req_token || snap.seq > cur.seq);
        if should_update {
            let epoch = delta_proj.epoch;
            self.client_streams.insert(
                (info.client_id, snap.thread_id.clone()),
                ClientStreamState {
                    resume_token: req_token,
                    instance_key: instance_key.to_owned(),
                    live_ptr,
                    seq: snap.seq,
                    last_verified_seq: snap.seq,
                    epoch,
                    proj: delta_proj,
                    synced: true,
                },
            );
        }
    }

    fn verify_delta_snapshot(
        &mut self,
        info: &SnapshotReplyInfo<'_>,
        req_resume: Option<(String, u64)>,
        identity: (&str, &str, Option<usize>),
        server: &Server,
    ) {
        let (resume_token, instance_key, live_ptr) = identity;
        let Some((req_token, since_seq)) =
            self.validate_delta_header(info, req_resume, resume_token)
        else {
            return;
        };
        let Some(base_proj) = self
            .checkpoints
            .get(&(info.client_slot, req_token.clone(), since_seq))
            .cloned()
        else {
            return;
        };
        let mut delta_proj = base_proj;
        for ev in &info.snap.events {
            delta_proj.apply(ev);
        }
        let delta_folded = delta_proj.snapshot();
        self.check_delta_against_live_state(info, &req_token, since_seq, &delta_folded, server);
        self.install_delta_stream(info, req_token, instance_key, live_ptr, delta_proj);
    }

    fn record_event_busy_and_message_id(
        &mut self,
        step: usize,
        client_slot: usize,
        client_id: u64,
        ev: &SessionEvent,
    ) {
        let tid = &ev.event.thread_id;
        if matches!(ev.event.event, EventKind::TurnStarted { .. })
            || matches!(
                &ev.event.event,
                EventKind::QueueUpdated {
                    steering,
                    follow_up,
                    ..
                } if !steering.is_empty() || !follow_up.is_empty()
            )
        {
            self.mark_thread_busy(tid);
        }
        if let EventKind::ItemCompleted {
            item:
                Item::Known(KnownItem::UserMessage {
                    message_id: Some(mid),
                    ..
                }),
            ..
        } = &ev.event.event
        {
            let delivered = self
                .client_delivered_mids
                .entry((client_id, tid.clone()))
                .or_default();
            if !delivered.insert(mid.clone()) {
                self.record(
                    InvariantId::MessageIdAtMostOnce,
                    step,
                    "message_id was delivered more than once in session/event stream",
                    format!(
                        "C{client_slot}(id={client_id}) thread={} mid={}",
                        tid.0, mid.0
                    ),
                );
            }
        }
    }

    fn record_new_instance_start(
        &mut self,
        step: usize,
        client_slot: usize,
        key: (u64, ThreadId),
        ev: &SessionEvent,
        server: &Server,
    ) {
        let tid = &ev.event.thread_id;
        let active_ptr = lock(&server.sessions)
            .get(tid)
            .filter(|live| !live.shutdown.is_cancelled())
            .map(|live| Arc::as_ptr(live) as usize);
        if let Some(prev) = self.client_streams.get(&key)
            && prev.synced
            && prev.live_ptr.is_some()
            && prev.live_ptr == active_ptr
        {
            self.record(
                InvariantId::NoOldInstanceEvents,
                step,
                "received duplicate ThreadStarted seq=1 while same live instance was active",
                format!(
                    "C{client_slot} thread={} prev_seq={} ev_seq={}",
                    tid.0, prev.seq, ev.seq
                ),
            );
            return;
        }
        self.client_streams.remove(&key);
    }

    fn advance_client_stream(
        &mut self,
        step: usize,
        client_slot: usize,
        key: &(u64, ThreadId),
        ev: &SessionEvent,
    ) {
        let tid = &ev.event.thread_id;
        let Some(stream) = self.client_streams.get_mut(key) else {
            return;
        };
        if ev.event.epoch.0 < stream.epoch.0 {
            let detail = format!(
                "C{client_slot} thread={} expected_epoch>={} got_epoch={} seq={}",
                tid.0, stream.epoch.0, ev.event.epoch.0, ev.seq
            );
            self.record(
                InvariantId::NoOldInstanceEvents,
                step,
                "received session/event from an older epoch",
                detail,
            );
            return;
        }
        if !stream.synced {
            return;
        }
        if ev.seq != stream.seq + 1 {
            let detail = format!(
                "C{client_slot} thread={} expected_seq={} got_seq={} epoch={}",
                tid.0,
                stream.seq + 1,
                ev.seq,
                ev.event.epoch.0
            );
            stream.synced = false;
            self.record(
                InvariantId::NoOldInstanceEvents,
                step,
                "received out-of-sequence or stale-instance session/event",
                detail,
            );
            return;
        }
        stream.seq = ev.seq;
        stream.epoch = ev.event.epoch;
        stream.proj.apply(&ev.event);
    }

    pub(super) fn record_session_event(
        &mut self,
        step: usize,
        client_slot: usize,
        client_id: u64,
        ev: &SessionEvent,
        server: &Server,
    ) {
        let tid = &ev.event.thread_id;
        self.apply_observed_thread_event(tid, ev.seq, &ev.event);
        self.check_thread_started_message_ids(step, tid, &ev.event);
        self.record_event_busy_and_message_id(step, client_slot, client_id, ev);

        let key = (client_id, tid.clone());
        let is_new_instance_start =
            matches!(ev.event.event, EventKind::ThreadStarted { .. }) && ev.seq == 1;
        if is_new_instance_start {
            self.record_new_instance_start(step, client_slot, key, ev, server);
            return;
        }
        self.advance_client_stream(step, client_slot, &key, ev);
    }

    pub(super) fn record_session_closed_notice(
        &mut self,
        step: usize,
        client_slot: usize,
        client_id: u64,
        closed: &SessionClosed,
        server: &Server,
        later_thread_started: bool,
    ) {
        let active_live = lock(&server.sessions)
            .get(&closed.thread_id)
            .filter(|live| !live.shutdown.is_cancelled())
            .cloned();
        if let Some(live) = active_live
            && !later_thread_started
        {
            self.record(
                InvariantId::NoStaleSessionClosed,
                step,
                "received session/closed while a reopened live session is active",
                format!(
                    "C{client_slot}(id={client_id}) thread={} active_ptr={:#x} error={:?}",
                    closed.thread_id.0,
                    Arc::as_ptr(&live) as usize,
                    closed.error
                ),
            );
        } else if self
            .held_sessions
            .contains(&(client_id, closed.thread_id.clone()))
            && closed.error.is_none()
            && !self.released_threads.contains(&closed.thread_id)
            && !self.injected_failure_threads.contains(&closed.thread_id)
        {
            self.record(
                InvariantId::NoStaleSessionClosed,
                step,
                "connected holder received session/closed without closing session",
                format!(
                    "C{client_slot}(id={client_id}) thread={}",
                    closed.thread_id.0
                ),
            );
        }
        if !later_thread_started {
            self.client_streams
                .remove(&(client_id, closed.thread_id.clone()));
            self.held_sessions
                .remove(&(client_id, closed.thread_id.clone()));
            self.group_held_threads.remove(&closed.thread_id);
            self.observed_thread_proj.remove(&closed.thread_id);
        }
    }

    pub(super) fn record_session_resync_notice(&mut self, client_id: u64, resync: &SessionResync) {
        if let Some(stream) = self
            .client_streams
            .get_mut(&(client_id, resync.thread_id.clone()))
        {
            stream.synced = false;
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

    fn check_thread_started_message_ids(&mut self, step: usize, tid: &ThreadId, ev: &Event) {
        let EventKind::ThreadStarted { thread, .. } = &ev.event else {
            return;
        };
        let mut seen = HashSet::new();
        for turn in &thread.turns {
            for item in &turn.items {
                if let Item::Known(KnownItem::UserMessage {
                    message_id: Some(mid),
                    ..
                }) = item
                    && !seen.insert(mid.clone())
                {
                    self.record(
                        InvariantId::MessageIdAtMostOnce,
                        step,
                        "duplicate message_id found in ThreadStarted turns",
                        format!("thread={} turn={} mid={}", tid.0, turn.id.0, mid.0),
                    );
                }
            }
        }
    }

    pub(super) fn check_step(&mut self, step: usize, server: &Server) {
        self.observe_server_sessions(step, server);
        self.update_in_flight_busy_preconditions(server);
        self.check_single_live_instance(step);
        self.check_completed_requests(step, server);
        self.check_open_sessions_stay_registered(step, server);
        self.check_step_leases(step, server);
        self.check_live_projections_match(step, server);
    }

    fn update_in_flight_busy_preconditions(&mut self, server: &Server) {
        let sessions = lock(&server.sessions);
        for req in self.requests.values_mut() {
            if req.replies != 0 || req.pre.session_was_busy {
                continue;
            }
            if let Some(tid) = req.kind.target_thread()
                && sessions.get(tid).is_some_and(|live| {
                    !live.shutdown.is_cancelled() && is_session_busy_or_waiting(live)
                })
            {
                req.pre.session_was_busy = true;
            }
        }
    }

    pub(super) fn check_final(
        &mut self,
        step: usize,
        server: &Server,
        home: &Path,
        in_flight_remaining: usize,
        group_seat_dirs: &[PathBuf],
        expected_group_files: &HashSet<PathBuf>,
    ) {
        self.check_step(step, server);
        self.check_closed_sessions_ended(step, server);
        self.check_session_files(step);
        self.check_quiescent_reservations(
            step,
            server,
            home,
            group_seat_dirs,
            expected_group_files,
        );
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

    fn collect_unrevoked_leases(&self, only_finished: bool) -> Vec<String> {
        let mut leaked = Vec::new();
        for obs in self.observed_lives.values() {
            if only_finished && !obs.pump_finished() {
                continue;
            }
            if let Some(live) = obs.weak.upgrade() {
                let has_bot = lock(&live.bot_lease).is_some();
                let has_task = lock(&live.task_lease).is_some();
                let has_mcp = lock(&live.mcp_lease).is_some();
                if has_bot || has_task || has_mcp {
                    leaked.push(format!(
                        "{}(bot={has_bot},task={has_task},mcp={has_mcp})",
                        obs.thread_id.0
                    ));
                }
            }
        }
        leaked.sort();
        leaked
    }

    fn check_leaked_run_credentials(&mut self, step: usize, home: &Path) {
        let run_dir = home.join("run");
        if !run_dir.is_dir() {
            return;
        }
        let Ok(entries) = std::fs::read_dir(&run_dir) else {
            return;
        };
        let mut leaked_creds = Vec::new();
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.starts_with("bot-session-") || name.starts_with("task-session-") {
                leaked_creds.push(name);
            }
        }
        if !leaked_creds.is_empty() {
            leaked_creds.sort();
            self.record(
                InvariantId::LeasesAndReservationsZero,
                step,
                "session credential files leaked in home/run after shutdown",
                leaked_creds.join(", "),
            );
        }
    }

    pub(super) fn check_post_shutdown(&mut self, step: usize, server: &Server, home: &Path) {
        let open_sessions = lock(&server.sessions).len();
        if open_sessions > 0 {
            self.record(
                InvariantId::LeasesAndReservationsZero,
                step,
                "server.sessions not empty after shutdown",
                format!("remaining_sessions={open_sessions}"),
            );
        }
        let opening_count = lock(&server.opening).len();
        if opening_count > 0 {
            self.record(
                InvariantId::LeasesAndReservationsZero,
                step,
                "server.opening not empty after shutdown",
                format!("remaining_opening={opening_count}"),
            );
        }
        let leaked_leases = self.collect_unrevoked_leases(false);
        if !leaked_leases.is_empty() {
            self.record(
                InvariantId::LeasesAndReservationsZero,
                step,
                "live session retained credential or MCP leases after shutdown",
                leaked_leases.join(", "),
            );
        }
        self.check_leaked_run_credentials(step, home);
    }

    fn update_observed_thread_proj(&mut self, tid: &ThreadId, seq: u64, proj: &SessionProjection) {
        let should_replace = self
            .observed_thread_proj
            .get(tid)
            .is_none_or(|(cur_seq, cur)| proj.epoch.0 > cur.epoch.0 || seq >= *cur_seq);
        if should_replace {
            self.observed_thread_proj
                .insert(tid.clone(), (seq, proj.clone()));
        }
    }

    fn apply_observed_thread_event(&mut self, tid: &ThreadId, seq: u64, ev: &Event) {
        let is_new_start = matches!(ev.event, EventKind::ThreadStarted { .. }) && seq == 1;
        if is_new_start {
            let mut fresh = SessionProjection::default();
            fresh.apply(ev);
            self.observed_thread_proj.insert(tid.clone(), (seq, fresh));
            return;
        }
        let entry = self
            .observed_thread_proj
            .entry(tid.clone())
            .or_insert_with(|| (0, SessionProjection::default()));
        if ev.epoch.0 > entry.1.epoch.0 || (ev.epoch == entry.1.epoch && seq > entry.0) {
            entry.0 = seq;
            entry.1.apply(ev);
        }
    }

    fn has_observed_active_work(&self, tid: &ThreadId) -> bool {
        self.observed_thread_proj.get(tid).is_some_and(|(_, proj)| {
            proj.busy() || crate::app_server::projection::has_active_subagent(proj)
        })
    }

    fn is_closed_session_still_allowed(&self, tid: &ThreadId) -> bool {
        let has_connected_holder = self
            .held_sessions
            .iter()
            .any(|(cid, held)| held == tid && !self.disconnected_clients.contains(cid));
        let group_held =
            self.group_held_threads.contains(tid) && !self.released_threads.contains(tid);
        let protected_by_keep_running = self.close_keep_running.get(tid).copied().unwrap_or(false)
            && self.has_observed_active_work(tid);
        has_connected_holder || group_held || protected_by_keep_running
    }

    fn check_closed_sessions_ended(&mut self, step: usize, server: &Server) {
        let registered: Vec<ThreadId> = {
            let sessions = lock(&server.sessions);
            sessions
                .iter()
                .filter(|(_, live)| !live.shutdown.is_cancelled())
                .map(|(tid, _)| tid.clone())
                .collect()
        };
        let mut leaked = Vec::new();
        for tid in registered {
            if self.closed_sessions.contains(&tid) && !self.is_closed_session_still_allowed(&tid) {
                leaked.push(tid.0);
            }
        }
        leaked.sort();
        for tid in leaked {
            self.record(
                InvariantId::ClosedSessionEnds,
                step,
                "closed session remained registered at quiescence",
                format!("thread_id={tid}"),
            );
        }
    }

    fn connected_held_threads(&self, server: &Server) -> HashSet<ThreadId> {
        let connected = lock(&server.clients);
        self.held_sessions
            .iter()
            .filter(|(cid, _)| connected.contains_key(cid))
            .map(|(_, tid)| tid.clone())
            .collect()
    }

    fn is_missing_registration_excused(
        &self,
        tid: &ThreadId,
        replacing: &HashSet<ThreadId>,
    ) -> bool {
        replacing.contains(tid)
            || self.in_flight_replaces.get(tid).copied().unwrap_or(0) > 0
            || self.released_threads.contains(tid)
            || self.injected_failure_threads.contains(tid)
    }

    fn check_open_sessions_stay_registered(&mut self, step: usize, server: &Server) {
        let should_be_registered = self.connected_held_threads(server);
        let replacing = self.threads_with_reserved_path(server);
        let sessions = lock(&server.sessions);
        let mut missing = Vec::new();
        for tid in should_be_registered {
            if self.is_missing_registration_excused(&tid, &replacing) {
                continue;
            }
            let registered = sessions
                .get(&tid)
                .is_some_and(|live| !live.shutdown.is_cancelled());
            if !registered {
                missing.push(tid.0);
            }
        }
        drop(sessions);
        missing.sort();
        for tid in missing {
            self.record(
                InvariantId::OpenSessionStaysRegistered,
                step,
                "open session held by connected client disappeared from server.sessions",
                format!("thread_id={tid}"),
            );
        }
    }

    fn threads_with_reserved_path(&self, server: &Server) -> HashSet<ThreadId> {
        let opening = lock(&server.opening);
        self.observed_lives
            .values()
            .filter(|live| opening.contains_key(&live.path))
            .map(|live| live.thread_id.clone())
            .collect()
    }

    fn check_disconnected_session_holders(&mut self, step: usize, server: &Server) {
        let connected = lock(&server.clients);
        let sessions = lock(&server.sessions);
        let mut stale_holders = Vec::new();
        for (tid, live) in sessions.iter() {
            if live.shutdown.is_cancelled() {
                continue;
            }
            let clients = lock(&live.clients);
            for cid in &clients.holders {
                if !connected.contains_key(cid) {
                    stale_holders.push(format!("holder c{cid} on {}", tid.0));
                }
            }
            for cid in &clients.input_blockers {
                if !connected.contains_key(cid) {
                    stale_holders.push(format!("blocker c{cid} on {}", tid.0));
                }
            }
        }
        drop(sessions);
        drop(connected);
        stale_holders.sort();
        for detail in stale_holders {
            self.record(
                InvariantId::LeasesAndReservationsZero,
                step,
                "disconnected client still holds session lease or input blocker",
                detail,
            );
        }
    }

    fn check_step_leases(&mut self, step: usize, server: &Server) {
        self.check_disconnected_session_holders(step, server);
        for detail in self.collect_unrevoked_leases(true) {
            self.record(
                InvariantId::LeasesAndReservationsZero,
                step,
                "finished live session still retains leases",
                detail,
            );
        }
    }

    fn check_quiescent_reservations(
        &mut self,
        step: usize,
        server: &Server,
        home: &Path,
        group_seat_dirs: &[PathBuf],
        expected_group_files: &HashSet<PathBuf>,
    ) {
        let opening_keys: Vec<String> = lock(&server.opening)
            .keys()
            .map(|p| p.display().to_string())
            .collect();
        if !opening_keys.is_empty() {
            self.record(
                InvariantId::LeasesAndReservationsZero,
                step,
                "server.opening retained leaked open reservations at quiescence",
                opening_keys.join(", "),
            );
        }

        #[cfg(feature = "workspace")]
        {
            let all_group_ids = server.bot_groups.group_session_ids(home);
            let persisted_ids = tiechui_workspace::BotGroupRegistry::new(home.to_path_buf())
                .all_group_session_ids()
                .unwrap_or_default();
            let mut leaked_ids: Vec<String> = all_group_ids
                .difference(&persisted_ids)
                .map(|id| id.0.clone())
                .collect();
            leaked_ids.sort();
            if !leaked_ids.is_empty() {
                self.record(
                    InvariantId::LeasesAndReservationsZero,
                    step,
                    "bot_groups retained leaked seat reservations at quiescence",
                    leaked_ids.join(", "),
                );
            }
        }

        if !group_seat_dirs.is_empty() {
            let mut leaked_files = Vec::new();
            for dir in group_seat_dirs {
                if dir.is_dir() {
                    collect_jsonl_files(dir, &mut |file| {
                        let norm = normalize_path(file);
                        if !expected_group_files.contains(&norm) {
                            leaked_files.push(norm.display().to_string());
                        }
                    });
                }
            }
            leaked_files.sort();
            if !leaked_files.is_empty() {
                self.record(
                    InvariantId::LeasesAndReservationsZero,
                    step,
                    "uncommitted or orphan group seat session files left on disk at quiescence",
                    leaked_files.join(", "),
                );
            }
        }
    }

    fn check_live_projections_match(&mut self, step: usize, server: &Server) {
        let sessions = lock(&server.sessions);
        let mut mismatches = Vec::new();
        for ((client_id, tid), stream) in &mut self.client_streams {
            if let Some(detail) = verify_live_client_stream(*client_id, tid, stream, &sessions) {
                mismatches.push(detail);
            }
        }
        drop(sessions);
        mismatches.sort();
        for detail in mismatches {
            self.record(
                InvariantId::SnapshotDeltaEquivalence,
                step,
                "client incremental projection diverged from authoritative full snapshot",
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

    fn check_session_files(&mut self, step: usize) {
        let cancel = CancellationToken::new();
        let mut paths: Vec<PathBuf> = self.known_paths.iter().cloned().collect();
        paths.sort();
        for path in paths {
            if !path.exists() {
                continue;
            }
            let store = match SessionStore::open_read_only(&path, &cancel) {
                Ok(store) => store,
                Err(err) => {
                    self.record(
                        InvariantId::SessionFileIntegrity,
                        step,
                        "session file on disk is unreadable or corrupted",
                        format!("path={} error={err}", path.display()),
                    );
                    continue;
                }
            };
            self.check_store_message_ids_unique(step, &path, &store);
        }
    }

    fn check_persisted_message_id(
        &mut self,
        step: usize,
        path: &Path,
        message: &str,
        mid: &str,
        seen: &mut HashSet<String>,
    ) {
        if !seen.insert(mid.to_owned()) {
            self.record(
                InvariantId::MessageIdAtMostOnce,
                step,
                message,
                format!("path={} mid={mid}", path.display()),
            );
        }
    }

    fn check_user_details_message_ids(
        &mut self,
        step: usize,
        path: &Path,
        details: &serde_json::Value,
        seen: &mut HashSet<String>,
    ) {
        if let Some(mid) = details
            .get("message_id")
            .and_then(serde_json::Value::as_str)
        {
            self.check_persisted_message_id(
                step,
                path,
                "duplicate message_id persisted in session file",
                mid,
                seen,
            );
        }
        if let Some(followers) = details
            .get("queue.followers")
            .and_then(serde_json::Value::as_array)
        {
            for follower in followers {
                if let Some(mid) = follower
                    .get("message_id")
                    .and_then(serde_json::Value::as_str)
                {
                    self.check_persisted_message_id(
                        step,
                        path,
                        "duplicate follower message_id persisted in session file",
                        mid,
                        seen,
                    );
                }
            }
        }
    }

    fn check_store_message_ids_unique(&mut self, step: usize, path: &Path, store: &SessionStore) {
        let Some(leaf) = store.current_leaf() else {
            return;
        };
        let Ok(branch) = store.path_to_root(leaf) else {
            return;
        };
        let mut seen = HashSet::new();
        for entry in branch {
            if let EntryKind::Message {
                message,
                details: Some(details),
                ..
            } = &entry.kind
                && message.role == Role::User
            {
                self.check_user_details_message_ids(step, path, details, &mut seen);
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

fn is_legitimate_connection_or_open_error(
    req: &TrackedRequest,
    code: i64,
    msg: &str,
    server: &Server,
) -> Option<bool> {
    if code == -32000 && msg == "client disconnected" {
        return Some(
            req.pre.client_disconnected || !lock(&server.clients).contains_key(&req.client_id),
        );
    }
    if msg.contains(INJECTED_OPEN_FAILURE_MARKER) {
        return Some(req.pre.open_failure_injected);
    }
    if code == -32602 && msg.starts_with("unknown fake model ") {
        return Some(req.pre.invalid_model_override);
    }
    None
}

fn is_legitimate_session_lifecycle_error(req: &TrackedRequest, msg: &str) -> Option<bool> {
    if msg == "session is not open"
        || (msg.starts_with("session ") && msg.ends_with(" is not open"))
    {
        return Some(req.pre.session_unopened_or_closed);
    }
    if msg == "session ended" || msg == "the session ended before it started" {
        return Some(
            req.pre.session_unopened_or_closed
                || req.pre.client_disconnected
                || req.pre.open_failure_injected,
        );
    }
    None
}

fn is_legitimate_session_change_error(req: &TrackedRequest, msg: &str) -> Option<bool> {
    if msg == "session changed while processing request" {
        return Some(
            matches!(
                req.kind,
                RequestKind::Submit { .. } | RequestKind::Reload { .. }
            ) && (req.pre.session_reloaded_or_switched || req.pre.session_unopened_or_closed),
        );
    }
    if msg == "session epoch changed while processing request" {
        return Some(
            matches!(
                req.kind,
                RequestKind::Submit { .. } | RequestKind::Reload { .. }
            ) && req.pre.session_reloaded_or_switched,
        );
    }
    if msg.ends_with("，无法切换运行时") {
        return Some(
            matches!(
                req.kind,
                RequestKind::Submit {
                    op: SubmitOpKind::SwitchRuntime { .. },
                    ..
                }
            ) && req.pre.session_was_busy,
        );
    }
    None
}

fn is_legitimate_group_open_seat_error(req: &TrackedRequest, msg: &str) -> bool {
    if msg == "源席位正在运行，无法分叉" {
        return req.pre.group_source_busy || req.pre.session_was_busy;
    }
    if msg == "源席位不在本房间" || msg == "找不到源席位" {
        return req.pre.seat_released_or_non_derived;
    }
    if msg.contains("最多") && msg.contains("个席位") {
        return req.pre.room_at_capacity;
    }
    false
}

fn is_legitimate_seat_mutation_error(req: &TrackedRequest, msg: &str, expected: &str) -> bool {
    msg == expected && req.pre.seat_released_or_non_derived
}

fn is_legitimate_group_send_error(req: &TrackedRequest, code: i64) -> bool {
    req.pre.seat_released_or_non_derived && matches!(code, -32602 | -32014 | -32015 | -32051)
}

fn is_legitimate_group_set_model_error(req: &TrackedRequest, code: i64) -> bool {
    req.pre.seat_released_or_non_derived && code == -32602
}

fn is_legitimate_group_error(req: &TrackedRequest, code: i64, msg: &str) -> bool {
    match &req.kind {
        RequestKind::GroupOpenSeat { .. } => is_legitimate_group_open_seat_error(req, msg),
        RequestKind::GroupReleaseSeat { .. } => {
            is_legitimate_seat_mutation_error(req, msg, "只能释放本房间的派生席")
        }
        RequestKind::GroupKeepSeat { .. } => {
            is_legitimate_seat_mutation_error(req, msg, "只能留下本房间的派生席")
        }
        RequestKind::GroupSend { .. } => is_legitimate_group_send_error(req, code),
        RequestKind::GroupSetModel { .. } => is_legitimate_group_set_model_error(req, code),
        RequestKind::OpenNew
        | RequestKind::OpenPath { .. }
        | RequestKind::Close { .. }
        | RequestKind::Submit { .. }
        | RequestKind::Reload { .. }
        | RequestKind::Snapshot { .. } => false,
    }
}

fn verify_live_client_stream(
    client_id: u64,
    tid: &ThreadId,
    stream: &mut ClientStreamState,
    sessions: &HashMap<ThreadId, Arc<Live>>,
) -> Option<String> {
    if !stream.synced || stream.seq == stream.last_verified_seq {
        return None;
    }
    let live = sessions.get(tid)?;
    if live.shutdown.is_cancelled() {
        return None;
    }
    let proj = lock(&live.projection);
    if proj.seq != stream.seq
        || proj.epoch() != stream.epoch
        || resume_instance_key(&proj.resume_token()) != stream.instance_key
    {
        return None;
    }
    stream.last_verified_seq = stream.seq;
    let full = proj.snapshot();
    let client_folded = stream.proj.snapshot();
    (client_folded != full).then(|| {
        format!(
            "c{client_id} thread={} seq={} client_len={} server_len={}",
            tid.0,
            stream.seq,
            client_folded.len(),
            full.len()
        )
    })
}

fn resume_instance_key(token: &str) -> String {
    match token.rsplit_once(':') {
        Some((prefix, _)) => prefix.to_owned(),
        None => token.to_owned(),
    }
}

fn collect_jsonl_files(dir: &Path, visit: &mut impl FnMut(&Path)) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_jsonl_files(&path, visit);
        } else if path.extension().and_then(|e| e.to_str()) == Some("jsonl") {
            visit(&path);
        }
    }
}

fn classify_unexpected_error(req: &TrackedRequest, msg: &str) -> String {
    if msg.contains("cannot acquire writer lock") {
        if req.pre.session_reloaded_or_switched {
            "writer lock during reload/switch".to_owned()
        } else {
            "writer lock".to_owned()
        }
    } else if let Some((_, tail)) = msg.rsplit_once(": ")
        && msg.contains(".jsonl:")
    {
        tail.to_owned()
    } else {
        msg.to_owned()
    }
}

fn exceeds_room_capacity(group_active_seats: usize, requested_count: usize) -> bool {
    #[cfg(feature = "workspace")]
    {
        group_active_seats + requested_count > tiechui_protocol::app::BOT_GROUP_MAX_SEATS
    }
    #[cfg(not(feature = "workspace"))]
    {
        let _ = (group_active_seats, requested_count);
        false
    }
}

fn normalize_path(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}
