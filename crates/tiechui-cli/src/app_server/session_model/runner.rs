//! Deterministic seed-driven runner for the app-server session lifecycle model checker.

use std::collections::HashMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::{Context, Poll, Wake, Waker};
use std::time::Duration;

use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tiechui_protocol::app::{SessionClosed, SessionEvent, SessionResync, Snapshot};
use tiechui_protocol::{InputContent, InputDelivery, Op, ThreadId};
use tiechui_runtime::{Launch, Registry};
use tiechui_session::SessionStore;
use tokio_util::sync::CancellationToken;

use super::actions::{
    BackgroundStep, ModelAction, Rng, SequenceConfig, SessionRpcAction, SubmitOpKind,
    generate_sequence,
};
use super::invariants::{InvariantViolation, ModelObserver};
use crate::app_server::client::{ClientLimits, ClientOut, ClientRx};
use crate::app_server::{RpcInFlightGuard, Server, lock};

const MAX_DRAIN_ROUNDS: usize = 512;
const VIRTUAL_TICK_MS: u64 = 25;

#[derive(Debug, Clone, Default)]
pub(super) struct RunStats {
    pub(super) open_new_sent: usize,
    pub(super) open_path_sent: usize,
    pub(super) close_sent: usize,
    pub(super) submit_sent: usize,
    pub(super) reload_sent: usize,
    pub(super) disconnects: usize,
    pub(super) reconnects: usize,
    pub(super) ok_replies: usize,
    pub(super) err_replies: usize,
    pub(super) concurrent_polls: usize,
    pub(super) multi_ready_polls: usize,
}

impl RunStats {
    pub(super) fn merge(&mut self, other: &Self) {
        self.open_new_sent += other.open_new_sent;
        self.open_path_sent += other.open_path_sent;
        self.close_sent += other.close_sent;
        self.submit_sent += other.submit_sent;
        self.reload_sent += other.reload_sent;
        self.disconnects += other.disconnects;
        self.reconnects += other.reconnects;
        self.ok_replies += other.ok_replies;
        self.err_replies += other.err_replies;
        self.concurrent_polls += other.concurrent_polls;
        self.multi_ready_polls += other.multi_ready_polls;
    }
}

#[derive(Debug, Clone)]
pub(super) struct RunReport {
    pub(super) trace: Vec<String>,
    pub(super) digest: String,
    pub(super) violations: Vec<InvariantViolation>,
    pub(super) stats: RunStats,
}

/// Occupies Tokio's sole blocking thread (`max_blocking_threads(1)`) so `spawn_blocking`
/// calls deterministically queue in FIFO order and cannot complete mid-poll.
struct BlockingGate {
    release: Option<std::sync::mpsc::Sender<()>>,
}

impl BlockingGate {
    fn acquire() -> Self {
        let (entered_tx, entered_rx) = std::sync::mpsc::channel::<()>();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        tokio::task::spawn_blocking(move || {
            let _ = entered_tx.send(());
            let _ = release_rx.recv();
        });
        entered_rx
            .recv()
            .expect("blocking gate thread failed to start");
        Self {
            release: Some(release_tx),
        }
    }

    fn flush(&mut self) {
        let Some(prev_release) = self.release.take() else {
            return;
        };
        let (next_entered_tx, next_entered_rx) = std::sync::mpsc::channel::<()>();
        let (next_release_tx, next_release_rx) = std::sync::mpsc::channel::<()>();
        tokio::task::spawn_blocking(move || {
            let _ = next_entered_tx.send(());
            let _ = next_release_rx.recv();
        });
        let _ = prev_release.send(());
        next_entered_rx
            .recv()
            .expect("blocking gate flush sentinel failed");
        self.release = Some(next_release_tx);
    }

    fn release(&mut self) {
        if let Some(tx) = self.release.take() {
            let _ = tx.send(());
        }
    }
}

impl Drop for BlockingGate {
    fn drop(&mut self) {
        self.release();
    }
}

struct WakeFlag {
    ready: AtomicBool,
}

impl WakeFlag {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            ready: AtomicBool::new(true),
        })
    }

    fn is_ready(&self) -> bool {
        self.ready.load(Ordering::Acquire)
    }

    fn take_ready(&self) -> bool {
        self.ready.swap(false, Ordering::AcqRel)
    }
}

impl Wake for WakeFlag {
    fn wake(self: Arc<Self>) {
        self.ready.store(true, Ordering::Release);
    }

    fn wake_by_ref(self: &Arc<Self>) {
        self.ready.store(true, Ordering::Release);
    }
}

struct ClientHandle {
    slot: usize,
    client_id: u64,
    out: ClientOut,
    rx: ClientRx,
    next_req_id: i64,
}

struct InFlightRequest {
    seq_id: usize,
    client_id: u64,
    req_id: i64,
    wake_flag: Arc<WakeFlag>,
    future: Pin<Box<dyn Future<Output = ()>>>,
}

struct PendingRequestMeta {
    method: String,
    bind_slot: Option<usize>,
}

#[derive(Clone)]
struct SessionBinding {
    thread_id: ThreadId,
    path: PathBuf,
}

#[derive(Clone)]
struct ResumeCursor {
    token: String,
    seq: u64,
}

struct CanonicalIds {
    thread_labels: HashMap<String, String>,
    path_labels: HashMap<PathBuf, String>,
    static_replacements: Vec<(String, String)>,
    next_session: usize,
}

impl CanonicalIds {
    fn new(home: &Path, work: &Path, boot_id: &str) -> Self {
        let mut static_replacements = vec![
            (boot_id.to_owned(), "<boot>".to_owned()),
            (normalize_path(home).display().to_string(), "<home>".into()),
            (home.display().to_string(), "<home>".into()),
            (normalize_path(work).display().to_string(), "<work>".into()),
            (work.display().to_string(), "<work>".into()),
        ];
        static_replacements.sort_by_key(|(raw, _)| std::cmp::Reverse(raw.len()));
        Self {
            thread_labels: HashMap::new(),
            path_labels: HashMap::new(),
            static_replacements,
            next_session: 0,
        }
    }

    fn register(&mut self, thread_id: &ThreadId, path: &Path) -> String {
        if let Some(existing) = self.thread_labels.get(&thread_id.0) {
            self.path_labels
                .entry(normalize_path(path))
                .or_insert_with(|| existing.clone());
            return existing.clone();
        }
        let norm = normalize_path(path);
        if let Some(existing) = self.path_labels.get(&norm) {
            let label = existing.clone();
            self.thread_labels
                .insert(thread_id.0.clone(), label.clone());
            return label;
        }
        let label = format!("S{}", self.next_session);
        self.next_session += 1;
        self.thread_labels
            .insert(thread_id.0.clone(), label.clone());
        self.path_labels.insert(norm, label.clone());
        label
    }

    fn label_for_thread(&mut self, thread_id: &ThreadId) -> String {
        if let Some(existing) = self.thread_labels.get(&thread_id.0) {
            return existing.clone();
        }
        let label = format!("S{}", self.next_session);
        self.next_session += 1;
        self.thread_labels
            .insert(thread_id.0.clone(), label.clone());
        label
    }

    fn sanitize_text(&self, text: &str) -> String {
        let mut out = text.to_owned();
        let mut path_pairs: Vec<(String, &String)> = self
            .path_labels
            .iter()
            .map(|(p, l)| (p.display().to_string(), l))
            .collect();
        path_pairs.sort_by_key(|(raw, _)| std::cmp::Reverse(raw.len()));
        for (raw, label) in path_pairs {
            out = out.replace(&raw, &format!("<path:{label}>"));
        }
        let mut thread_pairs: Vec<(&String, &String)> = self.thread_labels.iter().collect();
        thread_pairs.sort_by_key(|(raw, _)| std::cmp::Reverse(raw.len()));
        for (raw, label) in thread_pairs {
            out = out.replace(raw.as_str(), label);
        }
        for (raw, replacement) in &self.static_replacements {
            if !raw.is_empty() {
                out = out.replace(raw, replacement);
            }
        }
        out
    }
}

struct World {
    server: Arc<Server>,
    work_dir: PathBuf,
    active_clients: Vec<Option<usize>>,
    clients: Vec<ClientHandle>,
    slot_bindings: Vec<Option<SessionBinding>>,
    resume_cursors: HashMap<(usize, PathBuf), ResumeCursor>,
    canonical: CanonicalIds,
    in_flight: Vec<InFlightRequest>,
    request_meta: HashMap<(u64, i64), PendingRequestMeta>,
    next_in_flight_seq: usize,
    observer: ModelObserver,
    stats: RunStats,
    trace: Vec<String>,
    step: usize,
}

impl World {
    fn new(
        server: Arc<Server>,
        home_dir: &Path,
        work_dir: PathBuf,
        config: &SequenceConfig,
        preseeded: Vec<SessionBinding>,
    ) -> Self {
        let canonical = CanonicalIds::new(home_dir, &work_dir, &server.boot_id);
        let mut world = Self {
            server,
            work_dir,
            active_clients: vec![None; config.client_count],
            clients: Vec::new(),
            slot_bindings: vec![None; config.session_slots.max(preseeded.len())],
            resume_cursors: HashMap::new(),
            canonical,
            in_flight: Vec::new(),
            request_meta: HashMap::new(),
            next_in_flight_seq: 0,
            observer: ModelObserver::new(),
            stats: RunStats::default(),
            trace: Vec::new(),
            step: 0,
        };
        for (slot, binding) in preseeded.into_iter().enumerate() {
            world.canonical.register(&binding.thread_id, &binding.path);
            world.slot_bindings[slot] = Some(binding);
        }
        for slot in 0..config.client_count {
            world.connect_client(slot);
        }
        world
    }

    fn connect_client(&mut self, slot: usize) -> Option<u64> {
        if self.active_clients[slot].is_some() {
            return None;
        }
        let (client_id, out, rx) = self.server.add_client();
        let idx = self.clients.len();
        self.clients.push(ClientHandle {
            slot,
            client_id,
            out,
            rx,
            next_req_id: 0,
        });
        self.active_clients[slot] = Some(idx);
        Some(client_id)
    }

    fn disconnect_client(&mut self, slot: usize) -> Option<u64> {
        let idx = self.active_clients[slot].take()?;
        let id = self.clients[idx].client_id;
        self.server.remove_client(id);
        Some(id)
    }

    fn enqueue_rpc(
        &mut self,
        client_slot: usize,
        method: &str,
        params: Value,
        bind_slot: Option<usize>,
    ) -> bool {
        let Some(client_idx) = self.active_clients[client_slot] else {
            return false;
        };
        let (client_id, out, req_id) = {
            let client = &mut self.clients[client_idx];
            client.next_req_id += 1;
            (client.client_id, client.out.clone(), client.next_req_id)
        };
        let line = json!({
            "jsonrpc": "2.0",
            "id": req_id,
            "method": method,
            "params": params,
        })
        .to_string();
        self.server.touch();
        let Some(request) = self
            .server
            .parse_incoming_request(client_id, &out, line.as_bytes())
        else {
            return false;
        };
        let permit = out.inflight().clone().try_acquire_owned().ok();
        let inbound_seq = out.next_inbound_seq();
        lock(&self.server.cancels).begin_rpc(client_id, &request.id);
        let server = self.server.clone();
        let req_params = request.params.map_or(Value::Null, |p| json!(p));
        let future: Pin<Box<dyn Future<Output = ()>>> = Box::pin(async move {
            let _permit = permit;
            let cancel_guard = RpcInFlightGuard {
                server: server.clone(),
                client_id,
                rpc_id: request.id.clone(),
            };
            server
                .dispatch(
                    client_id,
                    inbound_seq,
                    &out,
                    request.id,
                    &request.method,
                    req_params,
                )
                .await;
            drop(cancel_guard);
            server.touch();
        });
        let seq_id = self.next_in_flight_seq;
        self.next_in_flight_seq += 1;
        self.observer
            .record_request_sent(client_slot, client_id, req_id, method);
        self.request_meta.insert(
            (client_id, req_id),
            PendingRequestMeta {
                method: method.to_owned(),
                bind_slot,
            },
        );
        self.in_flight.push(InFlightRequest {
            seq_id,
            client_id,
            req_id,
            wake_flag: WakeFlag::new(),
            future,
        });
        self.trace.push(format!(
            "enq:R{seq_id}:C{client_slot}(c{client_id})#{req_id}:{method}"
        ));
        true
    }

    fn ready_in_flight_indices(&self) -> Vec<usize> {
        self.in_flight
            .iter()
            .enumerate()
            .filter_map(|(idx, req)| req.wake_flag.is_ready().then_some(idx))
            .collect()
    }

    async fn poll_in_flight_at(&mut self, idx: usize) {
        if self.in_flight.len() >= 2 {
            self.stats.concurrent_polls += 1;
        }
        let req = &mut self.in_flight[idx];
        req.wake_flag.take_ready();
        let waker = Waker::from(req.wake_flag.clone());
        let outcome = tokio::task::unconstrained(PollOnce {
            future: req.future.as_mut(),
            waker,
        })
        .await;
        let seq_id = req.seq_id;
        match outcome {
            Poll::Pending => {
                self.trace.push(format!("poll:R{seq_id}:pending"));
            }
            Poll::Ready(()) => {
                let done = self.in_flight.remove(idx);
                self.observer
                    .record_request_future_done(done.client_id, done.req_id);
                self.trace.push(format!("poll:R{seq_id}:ready"));
            }
        }
        self.drain_client_messages();
        self.observer.check_step(self.step, &self.server);
    }

    fn drain_client_messages(&mut self) {
        let mut raw_messages = Vec::new();
        for client in &mut self.clients {
            while let Some(raw) = client.rx.try_recv() {
                raw_messages.push((client.slot, client.client_id, raw));
            }
        }
        for (slot, client_id, raw) in raw_messages {
            let msg: Value = serde_json::from_str(&raw).expect("server emitted invalid JSON-RPC");
            self.process_client_message(slot, client_id, &msg);
        }
    }

    fn process_client_message(&mut self, client_slot: usize, client_id: u64, msg: &Value) {
        if let Some(req_id) = msg.get("id").and_then(Value::as_i64) {
            self.process_rpc_reply(client_slot, client_id, req_id, msg);
            return;
        }
        if let Some(method) = msg.get("method").and_then(Value::as_str) {
            self.process_notification(client_slot, client_id, method, &msg["params"]);
        }
    }

    fn process_rpc_reply(&mut self, client_slot: usize, client_id: u64, req_id: i64, msg: &Value) {
        let has_result = msg.get("result").is_some();
        let has_error = msg.get("error").is_some();
        self.observer
            .record_reply_received(self.step, client_id, req_id, has_result, has_error);
        let meta = self.request_meta.get(&(client_id, req_id));
        let method = meta.map_or("unknown", |m| m.method.as_str()).to_owned();
        let bind_slot = meta.and_then(|m| m.bind_slot);
        if let Some(error) = msg.get("error") {
            self.stats.err_replies += 1;
            let code = error["code"].as_i64().unwrap_or(0);
            let raw_msg = error["message"].as_str().unwrap_or("");
            let clean = self.canonical.sanitize_text(raw_msg);
            self.trace.push(format!(
                "reply:C{client_slot}(c{client_id})#{req_id}:err({code}:{clean})"
            ));
            return;
        }
        self.stats.ok_replies += 1;
        let summary = self.summarize_ok_reply(client_slot, &method, bind_slot, &msg["result"]);
        self.trace.push(format!(
            "reply:C{client_slot}(c{client_id})#{req_id}:ok({summary})"
        ));
    }

    fn summarize_ok_reply(
        &mut self,
        client_slot: usize,
        method: &str,
        bind_slot: Option<usize>,
        result: &Value,
    ) -> String {
        if matches!(method, "session/open" | "session/reload")
            && let Ok(snap) = serde_json::from_value::<Snapshot>(result.clone())
        {
            let snap_path = PathBuf::from(&snap.path);
            let label = self.canonical.register(&snap.thread_id, &snap_path);
            self.observer
                .record_snapshot_identity(self.step, &snap_path, &snap.thread_id);
            if let Some(token) = snap.resume_token {
                self.resume_cursors.insert(
                    (client_slot, normalize_path(&snap_path)),
                    ResumeCursor {
                        token,
                        seq: snap.seq,
                    },
                );
            }
            if let Some(slot) = bind_slot
                && slot < self.slot_bindings.len()
            {
                self.slot_bindings[slot] = Some(SessionBinding {
                    thread_id: snap.thread_id.clone(),
                    path: snap_path,
                });
            }
            let epoch = snap.events.last().map_or(0, |e| e.epoch.0);
            return format!(
                "{method}:{label}:e{epoch}:seq{}:ev{}:{:?}",
                snap.seq,
                snap.events.len(),
                snap.mode
            );
        }
        method.to_owned()
    }

    fn process_notification(
        &mut self,
        client_slot: usize,
        client_id: u64,
        method: &str,
        params: &Value,
    ) {
        let tag = self.format_notification_tag(method, params);
        self.trace
            .push(format!("note:C{client_slot}(c{client_id}):{tag}"));
    }

    fn format_notification_tag(&mut self, method: &str, params: &Value) -> String {
        match method {
            "session/event" => self.format_session_event_tag(params),
            "session/closed" => match serde_json::from_value::<SessionClosed>(params.clone()) {
                Ok(closed) => {
                    let label = self.canonical.label_for_thread(&closed.thread_id);
                    format!("closed:{label}:err={}", closed.error.is_some())
                }
                Err(_) => "closed:invalid".to_owned(),
            },
            "session/resync" => match serde_json::from_value::<SessionResync>(params.clone()) {
                Ok(resync) => {
                    let label = self.canonical.label_for_thread(&resync.thread_id);
                    format!("resync:{label}:seq{}", resync.seq)
                }
                Err(_) => "resync:invalid".to_owned(),
            },
            other => other.to_owned(),
        }
    }

    fn format_session_event_tag(&mut self, params: &Value) -> String {
        let Ok(ev) = serde_json::from_value::<SessionEvent>(params.clone()) else {
            return "ev:invalid".to_owned();
        };
        let label = self.canonical.label_for_thread(&ev.event.thread_id);
        let kind = params
            .pointer("/event/event/kind")
            .and_then(Value::as_str)
            .unwrap_or("unknown");
        format!("ev:{label}:e{}:seq{}:{kind}", ev.event.epoch.0, ev.seq)
    }

    async fn execute_action(&mut self, action: ModelAction, gate: &mut BlockingGate) {
        self.trace
            .push(format!("act:{}:{}", self.step, action.format()));
        match action {
            ModelAction::Rpc(rpc) => self.execute_session_rpc(rpc),
            ModelAction::Disconnect { client } => {
                if let Some(cid) = self.disconnect_client(client) {
                    self.stats.disconnects += 1;
                    self.trace.push(format!("disc:C{client}(c{cid})"));
                }
            }
            ModelAction::Reconnect { client } => {
                if let Some(cid) = self.connect_client(client) {
                    self.stats.reconnects += 1;
                    self.trace.push(format!("conn:C{client}(c{cid})"));
                }
            }
            ModelAction::AdvanceInFlight { pick } => {
                self.advance_in_flight(pick, gate).await;
            }
            ModelAction::Background(step) => {
                self.run_background_step(step, gate).await;
            }
        }
        self.drain_client_messages();
        self.observer.check_step(self.step, &self.server);
    }

    fn execute_session_rpc(&mut self, rpc: SessionRpcAction) {
        match rpc {
            SessionRpcAction::OpenNew { client, slot } => {
                let params = json!({ "cwd": self.work_dir, "runtime": "fake" });
                if self.enqueue_rpc(client, "session/open", params, Some(slot)) {
                    self.stats.open_new_sent += 1;
                }
            }
            SessionRpcAction::OpenPath {
                client,
                slot,
                with_resume,
            } => self.enqueue_open_path(client, slot, with_resume),
            SessionRpcAction::Close {
                client,
                slot,
                keep_running,
            } => self.enqueue_slot_rpc(
                client,
                slot,
                "session/close",
                |thread_id| json!({ "thread_id": thread_id, "keep_running": keep_running }),
                |stats| stats.close_sent += 1,
            ),
            SessionRpcAction::Submit { client, slot, op } => {
                let built = build_submit_op(op, self.step);
                self.enqueue_slot_rpc(
                    client,
                    slot,
                    "session/submit",
                    |thread_id| json!({ "thread_id": thread_id, "op": built }),
                    |stats| stats.submit_sent += 1,
                );
            }
            SessionRpcAction::Reload { client, slot } => self.enqueue_slot_rpc(
                client,
                slot,
                "session/reload",
                |thread_id| json!({ "thread_id": thread_id }),
                |stats| stats.reload_sent += 1,
            ),
        }
    }

    fn enqueue_slot_rpc(
        &mut self,
        client: usize,
        slot: usize,
        method: &str,
        params: impl FnOnce(&ThreadId) -> Value,
        count: impl FnOnce(&mut RunStats),
    ) {
        let Some(thread_id) = self
            .slot_bindings
            .get(slot)
            .and_then(Option::as_ref)
            .map(|b| b.thread_id.clone())
        else {
            return;
        };
        if self.enqueue_rpc(client, method, params(&thread_id), None) {
            count(&mut self.stats);
        }
    }

    fn enqueue_open_path(&mut self, client: usize, slot: usize, with_resume: bool) {
        let Some(binding) = self
            .slot_bindings
            .get(slot)
            .and_then(Option::as_ref)
            .cloned()
        else {
            return;
        };
        let norm = normalize_path(&binding.path);
        let params = if with_resume && let Some(cursor) = self.resume_cursors.get(&(client, norm)) {
            json!({
                "path": binding.path,
                "resume_token": cursor.token,
                "since_seq": cursor.seq,
            })
        } else {
            json!({ "path": binding.path })
        };
        if self.enqueue_rpc(client, "session/open", params, None) {
            self.stats.open_path_sent += 1;
        }
    }

    async fn advance_in_flight(&mut self, pick: usize, gate: &mut BlockingGate) {
        if self.in_flight.is_empty() {
            return;
        }
        let mut ready = self.ready_in_flight_indices();
        if ready.is_empty() {
            self.wake_blocked_in_flight(gate).await;
            ready = self.ready_in_flight_indices();
        }
        if ready.len() >= 2 {
            self.stats.multi_ready_polls += 1;
        }
        if !ready.is_empty() {
            let idx = ready[pick % ready.len()];
            self.poll_in_flight_at(idx).await;
        }
    }

    async fn wake_blocked_in_flight(&mut self, gate: &mut BlockingGate) {
        self.yield_tokio().await;
        if !self.ready_in_flight_indices().is_empty() {
            return;
        }
        self.flush_blocking(gate).await;
        if !self.ready_in_flight_indices().is_empty() {
            return;
        }
        self.advance_virtual_time(VIRTUAL_TICK_MS).await;
    }

    async fn run_background_step(&mut self, step: BackgroundStep, gate: &mut BlockingGate) {
        match step {
            BackgroundStep::Yield => self.yield_tokio().await,
            BackgroundStep::FlushBlocking => self.flush_blocking(gate).await,
            BackgroundStep::Tick => self.advance_virtual_time(VIRTUAL_TICK_MS).await,
        }
    }

    async fn yield_tokio(&mut self) {
        self.trace.push("bg:yield".to_owned());
        tokio::task::yield_now().await;
        self.drain_client_messages();
        self.observer.check_step(self.step, &self.server);
    }

    async fn flush_blocking(&mut self, gate: &mut BlockingGate) {
        self.trace.push("bg:flush".to_owned());
        gate.flush();
        tokio::task::yield_now().await;
        self.drain_client_messages();
        self.observer.check_step(self.step, &self.server);
    }

    async fn advance_virtual_time(&mut self, ms: u64) {
        self.trace.push(format!("bg:tick({ms}ms)"));
        tokio::time::advance(Duration::from_millis(ms)).await;
        tokio::task::yield_now().await;
        self.drain_client_messages();
        self.observer.check_step(self.step, &self.server);
    }

    async fn drain_to_quiescence(&mut self, seed: u64, gate: &mut BlockingGate) {
        let mut drain_rng = Rng::new(seed ^ 0xa5a5_5a5a_d3c3_b4a5);
        for _ in 0..MAX_DRAIN_ROUNDS {
            if self.in_flight.is_empty() {
                break;
            }
            self.step += 1;
            let ready = self.ready_in_flight_indices();
            if !ready.is_empty() {
                let idx = ready[drain_rng.next_usize(ready.len())];
                self.poll_in_flight_at(idx).await;
            } else {
                self.wake_blocked_in_flight(gate).await;
            }
        }
        self.settle_background_tasks(gate).await;
        self.observer
            .check_final(self.step, &self.server, self.in_flight.len());
    }

    async fn settle_background_tasks(&mut self, gate: &mut BlockingGate) {
        let mut quiet_rounds = 0;
        for _ in 0..16 {
            let before = self.trace.len();
            self.yield_tokio().await;
            self.flush_blocking(gate).await;
            let has_closing_work = lock(&self.server.sessions)
                .values()
                .any(|live| live.shutdown.is_cancelled() || live.has_in_flight_end_snapshots());
            if self.trace.len() == before + 2 && !has_closing_work {
                quiet_rounds += 1;
                if quiet_rounds >= 2 {
                    break;
                }
            } else {
                quiet_rounds = 0;
            }
        }
    }
}

struct PollOnce<'a> {
    future: Pin<&'a mut dyn Future<Output = ()>>,
    waker: Waker,
}

impl Future for PollOnce<'_> {
    type Output = Poll<()>;

    fn poll(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        let mut req_cx = Context::from_waker(&this.waker);
        Poll::Ready(this.future.as_mut().poll(&mut req_cx))
    }
}

fn build_submit_op(kind: SubmitOpKind, step: usize) -> Op {
    match kind {
        SubmitOpKind::UserInputFollowUp => Op::UserInput {
            content: vec![InputContent::Text {
                text: format!("msg-{step}"),
            }],
            delivery: InputDelivery::FollowUp,
            client_id: None,
        },
        SubmitOpKind::UserInputSteer => Op::UserInput {
            content: vec![InputContent::Text {
                text: format!("steer-{step}"),
            }],
            delivery: InputDelivery::Steer,
            client_id: None,
        },
        SubmitOpKind::InputBlocked(blocked) => Op::InputState { blocked },
        SubmitOpKind::Interrupt => Op::InterruptIdle,
    }
}

fn normalize_path(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

fn compute_digest(trace: &[String]) -> String {
    let mut hasher = Sha256::new();
    for line in trace {
        hasher.update(line.as_bytes());
        hasher.update(b"\n");
    }
    let bytes = hasher.finalize();
    let mut hex = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        use std::fmt::Write as _;
        let _ = write!(hex, "{b:02x}");
    }
    hex
}

struct SessionTemplate {
    work_dir: PathBuf,
    files: Vec<(ThreadId, PathBuf, PathBuf)>,
}

impl SessionTemplate {
    fn create(root: &Path, count: usize) -> (tempfile::TempDir, Self) {
        let dir = tempfile::tempdir_in(root).expect("create session template tempdir");
        let tpl_home = dir.path().join("home");
        let work_dir = dir.path().join("work");
        std::fs::create_dir_all(&tpl_home).expect("create template home");
        std::fs::create_dir_all(&work_dir).expect("create template work");
        let tpl_home = normalize_path(&tpl_home);
        let work_dir = normalize_path(&work_dir);
        let cancel = CancellationToken::new();
        let mut files = Vec::with_capacity(count);
        for _ in 0..count {
            let store = SessionStore::create_for_runtime(
                &tpl_home,
                &work_dir,
                Some("fake"),
                false,
                &cancel,
            )
            .expect("create template fake session");
            let thread_id = ThreadId(store.header().id.clone());
            let abs = store.path().to_path_buf();
            let rel = abs
                .strip_prefix(&tpl_home)
                .expect("session path under template home")
                .to_path_buf();
            files.push((thread_id, abs, rel));
        }
        (dir, Self { work_dir, files })
    }

    fn materialize(&self, seq_home: &Path) -> Vec<SessionBinding> {
        let mut out = Vec::with_capacity(self.files.len());
        for (thread_id, src, rel) in &self.files {
            let dst = seq_home.join(rel);
            if let Some(parent) = dst.parent() {
                std::fs::create_dir_all(parent).expect("create session parent dir");
            }
            std::fs::copy(src, &dst).expect("copy template session file");
            out.push(SessionBinding {
                thread_id: thread_id.clone(),
                path: dst,
            });
        }
        out
    }
}

fn build_server(home: &Path) -> Arc<Server> {
    let usage = Arc::new(crate::usage::UsageService::new(
        crate::usage::UsageScanPaths::from_home(home.to_path_buf()),
    ));
    let runtimes = Arc::new(
        Registry::new(
            vec![Arc::new(tiechui_runtime::fake::FakeDriver)],
            Launch::default(),
        )
        .expect("build fake runtime registry"),
    );
    Server::with_limits_and_usage(home.to_path_buf(), ClientLimits::default(), usage, runtimes)
}

fn run_actions_with_template(
    root: &Path,
    seed: u64,
    config: &SequenceConfig,
    actions: &[ModelAction],
    template: &SessionTemplate,
) -> RunReport {
    let run_dir = tempfile::tempdir_in(root).expect("create isolated sequence tempdir");
    let seq_home = run_dir.path().join("home");
    std::fs::create_dir_all(&seq_home).expect("create seq home");

    let preseeded = template.materialize(&seq_home);
    let server = build_server(&seq_home);

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .max_blocking_threads(1)
        .start_paused(true)
        .build()
        .expect("build deterministic tokio runtime");

    let (trace, violations, stats) = rt.block_on(async {
        let mut gate = BlockingGate::acquire();
        let mut world = World::new(
            server.clone(),
            &seq_home,
            template.work_dir.clone(),
            config,
            preseeded,
        );
        for (i, &action) in actions.iter().enumerate() {
            world.step = i;
            world.execute_action(action, &mut gate).await;
        }
        world.drain_to_quiescence(seed, &mut gate).await;
        gate.release();
        server.shutdown_all().await;
        (world.trace, world.observer.violations, world.stats)
    });

    drop(rt);
    let digest = compute_digest(&trace);
    RunReport {
        trace,
        digest,
        violations,
        stats,
    }
}

pub(super) fn run_actions(
    root: &Path,
    seed: u64,
    config: &SequenceConfig,
    actions: &[ModelAction],
) -> RunReport {
    let (_tpl_dir, template) = SessionTemplate::create(root, config.preseeded_slots);
    run_actions_with_template(root, seed, config, actions, &template)
}

pub(super) fn run_seeds_sequential(
    root: &Path,
    seeds: &[u64],
    config: &SequenceConfig,
) -> Vec<(u64, RunReport)> {
    let (_tpl_dir, template) = SessionTemplate::create(root, config.preseeded_slots);
    seeds
        .iter()
        .map(|&seed| {
            let actions = generate_sequence(seed, config);
            (
                seed,
                run_actions_with_template(root, seed, config, &actions, &template),
            )
        })
        .collect()
}

pub(super) fn run_seeds_parallel(
    root: &Path,
    seeds: &[u64],
    config: &SequenceConfig,
    workers: usize,
) -> Vec<(u64, RunReport)> {
    let (_tpl_dir, template) = SessionTemplate::create(root, config.preseeded_slots);
    let template = &template;
    let workers = workers.max(1).min(seeds.len().max(1));
    let chunk_size = seeds.len().div_ceil(workers);
    let mut results: Vec<(u64, RunReport)> = std::thread::scope(|scope| {
        let mut handles = Vec::new();
        for chunk in seeds.chunks(chunk_size) {
            handles.push(scope.spawn(move || {
                chunk
                    .iter()
                    .map(|&seed| {
                        let actions = generate_sequence(seed, config);
                        (
                            seed,
                            run_actions_with_template(root, seed, config, &actions, template),
                        )
                    })
                    .collect::<Vec<_>>()
            }));
        }
        let mut out = Vec::with_capacity(seeds.len());
        for handle in handles {
            out.extend(handle.join().expect("model worker thread panicked"));
        }
        out
    });
    results.sort_by_key(|(seed, _)| *seed);
    results
}
