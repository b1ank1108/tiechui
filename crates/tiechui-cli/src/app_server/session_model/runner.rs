//! Deterministic seed-driven runner for the app-server session lifecycle model checker.

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Wake, Waker};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tiechui_module_api::async_trait;
#[cfg(feature = "workspace")]
use tiechui_protocol::app::{
    BotGroupEvent, BotGroupEventKind, BotGroupMessage, BotGroupOpenSeatResult, BotGroupRecord,
    BotGroupTurn, BotGroupTurnStatus, BotRecord,
};
use tiechui_protocol::app::{ResumeMode, SessionClosed, SessionEvent, SessionResync, Snapshot};
use tiechui_protocol::{
    EventKind, InputContent, InputDelivery, Item, KnownItem, Op, RuntimeCapabilities, ThreadId,
};
use tiechui_runtime::{Backend, Driver, Launch, ModelCatalogue, Probe, Registry};
use tiechui_session::SessionStore;
use tokio_util::sync::CancellationToken;

use super::actions::{
    BackgroundStep, GroupAction, ModelAction, Rng, SequenceConfig, SessionRpcAction, SubmitOpKind,
    generate_sequence,
};
use super::invariants::{
    INJECTED_OPEN_FAILURE_MARKER, InvariantViolation, ModelObserver, ReplyInfo, RequestKind,
    SentRequest, SnapshotReplyInfo,
};
use crate::app_server::client::{ClientLimits, ClientOut, ClientRx};
use crate::app_server::{RpcInFlightGuard, Server, is_session_busy_or_waiting, lock};

const MAX_DRAIN_ROUNDS: usize = 512;
const MAX_SETTLE_POLLS: usize = 32;
const VIRTUAL_TICK_MS: u64 = 25;
pub(super) const ALT_FAKE_RUNTIME: &str = "fake-alt";

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(super) struct RunStats {
    pub(super) open_new_sent: usize,
    pub(super) open_path_sent: usize,
    pub(super) close_sent: usize,
    pub(super) submit_sent: usize,
    pub(super) reload_sent: usize,
    pub(super) snapshot_sent: usize,
    pub(super) switch_runtime_sent: usize,
    pub(super) switch_runtime_ok: usize,
    pub(super) keep_running_on_busy: usize,
    pub(super) background_closed_seen: usize,
    pub(super) group_send_sent: usize,
    pub(super) group_viewer_open_sent: usize,
    pub(super) group_seat_open_sent: usize,
    pub(super) group_seat_release_sent: usize,
    pub(super) injected_failures_fired: usize,
    pub(super) delta_resumes_seen: usize,
    pub(super) message_ids_delivered: usize,
    pub(super) opens_completed_during_actions: usize,
    pub(super) opens_completed_during_drain: usize,
    pub(super) actions_on_open_session: usize,
    pub(super) total_session_actions: usize,
    pub(super) disconnects: usize,
    pub(super) reconnects: usize,
    pub(super) ok_replies: usize,
    pub(super) err_replies: usize,
    pub(super) concurrent_polls: usize,
    pub(super) multi_ready_polls: usize,
    pub(super) client_queue_overflows: usize,
}

impl RunStats {
    pub(super) fn merge(&mut self, other: &Self) {
        self.open_new_sent += other.open_new_sent;
        self.open_path_sent += other.open_path_sent;
        self.close_sent += other.close_sent;
        self.submit_sent += other.submit_sent;
        self.reload_sent += other.reload_sent;
        self.snapshot_sent += other.snapshot_sent;
        self.switch_runtime_sent += other.switch_runtime_sent;
        self.switch_runtime_ok += other.switch_runtime_ok;
        self.keep_running_on_busy += other.keep_running_on_busy;
        self.background_closed_seen += other.background_closed_seen;
        self.group_send_sent += other.group_send_sent;
        self.group_viewer_open_sent += other.group_viewer_open_sent;
        self.group_seat_open_sent += other.group_seat_open_sent;
        self.group_seat_release_sent += other.group_seat_release_sent;
        self.injected_failures_fired += other.injected_failures_fired;
        self.delta_resumes_seen += other.delta_resumes_seen;
        self.message_ids_delivered += other.message_ids_delivered;
        self.opens_completed_during_actions += other.opens_completed_during_actions;
        self.opens_completed_during_drain += other.opens_completed_during_drain;
        self.actions_on_open_session += other.actions_on_open_session;
        self.total_session_actions += other.total_session_actions;
        self.disconnects += other.disconnects;
        self.reconnects += other.reconnects;
        self.ok_replies += other.ok_replies;
        self.err_replies += other.err_replies;
        self.concurrent_polls += other.concurrent_polls;
        self.multi_ready_polls += other.multi_ready_polls;
        self.client_queue_overflows += other.client_queue_overflows;
    }
}

#[derive(Debug, Clone)]
pub(super) struct RunReport {
    pub(super) trace: Vec<String>,
    pub(super) digest: String,
    pub(super) violations: Vec<InvariantViolation>,
    pub(super) stats: RunStats,
    pub(super) symlink_home: bool,
}

#[derive(Default)]
struct FailSchedule {
    countdown: Option<usize>,
    fired: usize,
}

impl FailSchedule {
    fn arm(&mut self, skip: usize) {
        self.countdown = Some(skip);
    }

    fn is_armed(&self) -> bool {
        self.countdown.is_some()
    }

    fn take_failure(&mut self) -> bool {
        match self.countdown {
            Some(0) => {
                self.countdown = None;
                self.fired += 1;
                true
            }
            Some(n) => {
                self.countdown = Some(n - 1);
                false
            }
            None => false,
        }
    }

    fn fired_count(&self) -> usize {
        self.fired
    }
}

struct ModelFakeDriver {
    id: &'static str,
    label: &'static str,
    fail: Arc<Mutex<FailSchedule>>,
}

impl ModelFakeDriver {
    fn new(id: &'static str, label: &'static str, fail: Arc<Mutex<FailSchedule>>) -> Self {
        Self { id, label, fail }
    }
}

#[async_trait]
impl Driver for ModelFakeDriver {
    fn id(&self) -> &'static str {
        self.id
    }

    fn label(&self) -> &'static str {
        self.label
    }

    fn capabilities(&self) -> RuntimeCapabilities {
        tiechui_runtime::fake::FakeDriver.capabilities()
    }

    fn gated_ops(&self) -> &'static [&'static str] {
        tiechui_runtime::fake::FakeDriver.gated_ops()
    }

    async fn probe(&self, launch: &Launch) -> Probe {
        tiechui_runtime::fake::FakeDriver.probe(launch).await
    }

    async fn list_models(&self, launch: &Launch) -> Result<ModelCatalogue, String> {
        let mut cat = tiechui_runtime::fake::FakeDriver
            .list_models(launch)
            .await?;
        for model in &mut cat.models {
            model.provider = self.id.to_owned();
        }
        Ok(cat)
    }

    fn backend(&self, launch: &Launch) -> Result<Box<dyn Backend>, String> {
        if lock(&self.fail).take_failure() {
            return Err(INJECTED_OPEN_FAILURE_MARKER.to_owned());
        }
        tiechui_runtime::fake::FakeDriver.backend(launch)
    }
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
    is_switch_runtime: bool,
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

#[cfg(feature = "workspace")]
#[derive(Clone)]
struct GroupSeatEntry {
    seat_id: String,
    name: String,
    session_id: ThreadId,
    session_path: PathBuf,
    is_derived: bool,
    released: bool,
    override_runtime: Option<String>,
    current_runtime: String,
}

#[cfg(feature = "workspace")]
struct GroupWorld {
    group_id: String,
    seats: Vec<GroupSeatEntry>,
    next_cold_idx: usize,
    active_ops: HashMap<(String, String), ThreadId>,
    replacing_threads: HashSet<ThreadId>,
    expected_group_files: HashSet<PathBuf>,
}

#[cfg(feature = "workspace")]
impl GroupWorld {
    fn active_seat_count(&self) -> usize {
        self.seats.iter().filter(|s| !s.released).count()
    }

    fn seat_at(&self, index: usize) -> Option<&GroupSeatEntry> {
        if self.seats.is_empty() {
            return None;
        }
        Some(&self.seats[index % self.seats.len()])
    }

    fn derived_or_seat_at(&self, index: usize) -> Option<&GroupSeatEntry> {
        let derived: Vec<&GroupSeatEntry> = self
            .seats
            .iter()
            .filter(|s| s.is_derived && !s.released)
            .collect();
        if !derived.is_empty() {
            return Some(derived[index % derived.len()]);
        }
        self.seat_at(index)
    }

    fn sync_from_record(
        &mut self,
        record: &BotGroupRecord,
        canonical: &mut CanonicalIds,
        observer: &mut ModelObserver,
    ) {
        for member in &record.members {
            let path = PathBuf::from(&member.session_path);
            let norm = normalize_path(&path);
            self.expected_group_files.insert(norm);
            observer.register_known_path(&path);
            canonical.register(&member.session_id, &path);
            canonical.register_entity("SEAT", &member.seat_id);
            if !self.seats.iter().any(|s| s.seat_id == member.seat_id) {
                let name = member
                    .derived
                    .as_ref()
                    .map(|d| d.name.clone())
                    .unwrap_or_else(|| member.seat_id.clone());
                let runtime = member
                    .derived
                    .as_ref()
                    .map(|d| d.runtime.clone())
                    .unwrap_or_else(|| "fake".to_owned());
                self.seats.push(GroupSeatEntry {
                    seat_id: member.seat_id.clone(),
                    name,
                    session_id: member.session_id.clone(),
                    session_path: path,
                    is_derived: member.derived.is_some(),
                    released: false,
                    override_runtime: None,
                    current_runtime: runtime,
                });
            }
        }
        for rel in &record.released_seats {
            if let Some(seat) = self.seats.iter_mut().find(|s| s.seat_id == rel.seat_id)
                && !seat.released
            {
                seat.released = true;
                observer.mark_seat_released(&seat.seat_id, Some(&seat.session_id));
            }
        }
    }
}

struct CanonicalIds {
    thread_labels: HashMap<String, String>,
    path_labels: HashMap<PathBuf, String>,
    entity_labels: HashMap<String, String>,
    static_replacements: Vec<(String, String)>,
    next_session: usize,
    next_entity: usize,
}

impl CanonicalIds {
    fn new(home: &Path, real_home: &Path, work: &Path, boot_id: &str) -> Self {
        let mut static_replacements = vec![
            (boot_id.to_owned(), "<boot>".to_owned()),
            (real_home.display().to_string(), "<home>".into()),
            (home.display().to_string(), "<home>".into()),
            (normalize_path(work).display().to_string(), "<work>".into()),
            (work.display().to_string(), "<work>".into()),
        ];
        static_replacements.sort_by_key(|(raw, _)| std::cmp::Reverse(raw.len()));
        static_replacements.dedup();
        Self {
            thread_labels: HashMap::new(),
            path_labels: HashMap::new(),
            entity_labels: HashMap::new(),
            static_replacements,
            next_session: 0,
            next_entity: 0,
        }
    }

    fn register_entity(&mut self, prefix: &str, raw: &str) -> String {
        if let Some(existing) = self.entity_labels.get(raw) {
            return existing.clone();
        }
        let label = format!("{prefix}{}", self.next_entity);
        self.next_entity += 1;
        self.entity_labels.insert(raw.to_owned(), label.clone());
        label
    }

    fn register(&mut self, thread_id: &ThreadId, path: &Path) -> String {
        let norm = normalize_path(path);
        if let Some(existing) = self.thread_labels.get(&thread_id.0) {
            let label = existing.clone();
            self.path_labels
                .entry(norm)
                .or_insert_with(|| label.clone());
            self.path_labels
                .entry(path.to_path_buf())
                .or_insert_with(|| label.clone());
            return label;
        }
        if let Some(existing) = self.path_labels.get(&norm) {
            let label = existing.clone();
            self.thread_labels
                .insert(thread_id.0.clone(), label.clone());
            self.path_labels
                .entry(path.to_path_buf())
                .or_insert_with(|| label.clone());
            return label;
        }
        let label = format!("S{}", self.next_session);
        self.next_session += 1;
        self.thread_labels
            .insert(thread_id.0.clone(), label.clone());
        self.path_labels.insert(norm, label.clone());
        self.path_labels.insert(path.to_path_buf(), label.clone());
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
        let mut entity_pairs: Vec<(&String, &String)> = self.entity_labels.iter().collect();
        entity_pairs.sort_by_key(|(raw, _)| std::cmp::Reverse(raw.len()));
        for (raw, label) in entity_pairs {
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
    home_dir: PathBuf,
    work_dir: PathBuf,
    fail: Arc<Mutex<FailSchedule>>,
    fail_fired_seen: usize,
    active_clients: Vec<Option<usize>>,
    clients: Vec<ClientHandle>,
    slot_bindings: Vec<Option<SessionBinding>>,
    resume_cursors: HashMap<(usize, PathBuf), ResumeCursor>,
    #[cfg(feature = "workspace")]
    group: Option<GroupWorld>,
    canonical: CanonicalIds,
    in_flight: Vec<InFlightRequest>,
    request_meta: HashMap<(u64, i64), PendingRequestMeta>,
    next_in_flight_seq: usize,
    observer: ModelObserver,
    stats: RunStats,
    trace: Vec<String>,
    step: usize,
    in_drain: bool,
}

impl World {
    fn new(
        server: Arc<Server>,
        home_dir: PathBuf,
        real_home: &Path,
        work_dir: PathBuf,
        fail: Arc<Mutex<FailSchedule>>,
        config: &SequenceConfig,
        preseeded: Vec<SessionBinding>,
    ) -> Self {
        let canonical = CanonicalIds::new(&home_dir, real_home, &work_dir, &server.boot_id);
        let mut world = Self {
            server,
            home_dir,
            work_dir,
            fail,
            fail_fired_seen: 0,
            active_clients: vec![None; config.client_count],
            clients: Vec::new(),
            slot_bindings: vec![None; config.session_slots.max(preseeded.len())],
            resume_cursors: HashMap::new(),
            #[cfg(feature = "workspace")]
            group: None,
            canonical,
            in_flight: Vec::new(),
            request_meta: HashMap::new(),
            next_in_flight_seq: 0,
            observer: ModelObserver::new(),
            stats: RunStats::default(),
            trace: Vec::new(),
            step: 0,
            in_drain: false,
        };
        for (slot, binding) in preseeded.into_iter().enumerate() {
            world.canonical.register(&binding.thread_id, &binding.path);
            world.observer.register_known_path(&binding.path);
            world.slot_bindings[slot] = Some(binding);
        }
        for slot in 0..config.client_count {
            world.connect_client(slot);
        }
        world
    }

    #[cfg(feature = "workspace")]
    async fn setup_group(&mut self, gate: &mut BlockingGate) {
        let (setup_cid, setup_out, mut setup_rx) = self.server.add_client();
        let mut setup = SetupClient {
            server: &self.server,
            client_id: setup_cid,
            out: &setup_out,
            rx: &mut setup_rx,
            next_id: 0,
        };
        let dev: BotRecord = setup
            .call(
                "bots/create",
                json!({ "name": "开发", "runtime": "fake", "model": "fake-model" }),
                gate,
            )
            .await;
        let qa: BotRecord = setup
            .call(
                "bots/create",
                json!({ "name": "测试", "runtime": "fake", "model": "fake-model" }),
                gate,
            )
            .await;
        let group: BotGroupRecord = setup
            .call(
                "bots/groups/create",
                json!({ "name": "评审", "resident_seat_ids": [dev.id, qa.id] }),
                gate,
            )
            .await;
        self.server.remove_client(setup_cid);
        for client in &mut self.clients {
            while client.rx.try_recv().is_some() {}
        }

        self.canonical.register_entity("G", &group.id);
        self.canonical.register_entity("SEAT", &dev.id);
        self.canonical.register_entity("SEAT", &qa.id);

        let mut expected_group_files = HashSet::new();
        let mut seats = Vec::new();
        for member in &group.members {
            let name = if member.seat_id == dev.id {
                dev.name.clone()
            } else {
                qa.name.clone()
            };
            let path = PathBuf::from(&member.session_path);
            expected_group_files.insert(normalize_path(&path));
            self.observer.register_known_path(&path);
            self.canonical.register(&member.session_id, &path);
            seats.push(GroupSeatEntry {
                seat_id: member.seat_id.clone(),
                name,
                session_id: member.session_id.clone(),
                session_path: path,
                is_derived: false,
                released: false,
                override_runtime: None,
                current_runtime: "fake".to_owned(),
            });
        }
        self.group = Some(GroupWorld {
            group_id: group.id,
            seats,
            next_cold_idx: 1,
            active_ops: HashMap::new(),
            replacing_threads: HashSet::new(),
            expected_group_files,
        });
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
        self.observer.record_client_disconnected(id);
        self.server.remove_client(id);
        Some(id)
    }

    fn sync_fail_counter(&mut self) {
        let fired = lock(&self.fail).fired_count();
        if fired > self.fail_fired_seen {
            let delta = fired - self.fail_fired_seen;
            self.fail_fired_seen = fired;
            self.stats.injected_failures_fired += delta;
            self.observer.record_open_failure_fired();
        }
    }

    fn enqueue_rpc(
        &mut self,
        client_slot: usize,
        method: &str,
        params: Value,
        kind: RequestKind,
        bind_slot: Option<usize>,
        seat_is_derived: bool,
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
        let is_switch_runtime = matches!(
            kind,
            RequestKind::Submit {
                op: SubmitOpKind::SwitchRuntime { .. },
                ..
            }
        );
        #[cfg(feature = "workspace")]
        let group_active_seats = self.group.as_ref().map_or(0, GroupWorld::active_seat_count);
        #[cfg(not(feature = "workspace"))]
        let group_active_seats = 0;
        let open_failure_armed = lock(&self.fail).is_armed();
        self.observer.record_request_sent(
            SentRequest {
                client_slot,
                client_id,
                req_id,
                method,
                kind,
                group_active_seats,
                seat_is_derived,
                open_failure_armed,
            },
            &self.server,
        );
        self.request_meta.insert(
            (client_id, req_id),
            PendingRequestMeta {
                method: method.to_owned(),
                bind_slot,
                is_switch_runtime,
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
                self.sync_fail_counter();
                self.trace.push(format!("poll:R{seq_id}:pending"));
            }
            Poll::Ready(()) => {
                let done = self.in_flight.remove(idx);
                self.sync_fail_counter();
                self.observer
                    .record_request_future_done(done.client_id, done.req_id);
                self.trace.push(format!("poll:R{seq_id}:ready"));
            }
        }
        self.drain_client_messages();
        self.observer.check_step(self.step, &self.server);
    }

    fn drain_client_messages(&mut self) {
        self.sync_fail_counter();
        for idx in self.active_clients.iter().flatten() {
            if self.clients[*idx].out.is_disconnected() {
                self.stats.client_queue_overflows += 1;
            }
        }
        let mut parsed_messages: Vec<(usize, u64, Value)> = Vec::new();
        for client in &mut self.clients {
            while let Some(raw) = client.rx.try_recv() {
                let msg: Value =
                    serde_json::from_str(&raw).expect("server emitted invalid JSON-RPC");
                parsed_messages.push((client.slot, client.client_id, msg));
            }
        }
        for idx in 0..parsed_messages.len() {
            let (slot, client_id, ref msg) = parsed_messages[idx];
            let later_thread_started = is_closed_followed_by_reopen(&parsed_messages, idx);
            let msg_cloned = msg.clone();
            self.process_client_message(slot, client_id, &msg_cloned, later_thread_started);
        }
    }

    fn process_client_message(
        &mut self,
        client_slot: usize,
        client_id: u64,
        msg: &Value,
        later_thread_started: bool,
    ) {
        if let Some(req_id) = msg.get("id").and_then(Value::as_i64) {
            self.process_rpc_reply(client_slot, client_id, req_id, msg);
            return;
        }
        if let Some(method) = msg.get("method").and_then(Value::as_str) {
            self.process_notification(
                client_slot,
                client_id,
                method,
                &msg["params"],
                later_thread_started,
            );
        }
    }

    fn process_rpc_reply(&mut self, client_slot: usize, client_id: u64, req_id: i64, msg: &Value) {
        let has_result = msg.get("result").is_some();
        let has_error = msg.get("error").is_some();
        let error_tuple = msg.get("error").map(|err| {
            (
                err["code"].as_i64().unwrap_or(0),
                err["message"].as_str().unwrap_or(""),
            )
        });
        self.observer.record_reply_received(
            ReplyInfo {
                step: self.step,
                client_id,
                req_id,
                has_result,
                has_error,
                error: error_tuple,
            },
            &self.server,
        );
        let meta = self.request_meta.get(&(client_id, req_id));
        let method = meta.map_or("unknown", |m| m.method.as_str()).to_owned();
        let bind_slot = meta.and_then(|m| m.bind_slot);
        let is_switch_runtime = meta.is_some_and(|m| m.is_switch_runtime);
        if let Some((code, raw_msg)) = error_tuple {
            self.stats.err_replies += 1;
            let clean = self.canonical.sanitize_text(raw_msg);
            self.trace.push(format!(
                "reply:C{client_slot}(c{client_id})#{req_id}:err({code}:{clean})"
            ));
            return;
        }
        self.stats.ok_replies += 1;
        if is_switch_runtime {
            self.stats.switch_runtime_ok += 1;
        }
        let summary = self.summarize_ok_reply(
            client_slot,
            client_id,
            req_id,
            &method,
            bind_slot,
            &msg["result"],
        );
        self.trace.push(format!(
            "reply:C{client_slot}(c{client_id})#{req_id}:ok({summary})"
        ));
    }

    fn record_open_completed(&mut self) {
        if self.in_drain {
            self.stats.opens_completed_during_drain += 1;
        } else {
            self.stats.opens_completed_during_actions += 1;
        }
    }

    fn summarize_snapshot_reply(
        &mut self,
        client_slot: usize,
        client_id: u64,
        req_id: i64,
        method: &str,
        bind_slot: Option<usize>,
        snap: Snapshot,
    ) -> String {
        let snap_path = PathBuf::from(&snap.path);
        let label = self.canonical.register(&snap.thread_id, &snap_path);
        if method == "session/open" {
            self.record_open_completed();
        }
        if snap.mode == Some(ResumeMode::Delta) {
            self.stats.delta_resumes_seen += 1;
        }
        self.observer.record_snapshot_reply(
            SnapshotReplyInfo {
                step: self.step,
                client_slot,
                client_id,
                req_id,
                snap: &snap,
            },
            &self.server,
        );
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
        let rt = snap.runtime.as_deref().unwrap_or("chui");
        format!(
            "{method}:{label}:{rt}:e{epoch}:seq{}:ev{}:{:?}",
            snap.seq,
            snap.events.len(),
            snap.mode
        )
    }

    #[cfg(feature = "workspace")]
    fn summarize_group_open_seat_reply(&mut self, opened: BotGroupOpenSeatResult) -> String {
        if let Some(group) = &mut self.group {
            group.sync_from_record(&opened.group, &mut self.canonical, &mut self.observer);
            for seat_id in &opened.seat_ids {
                if let Some(entry) = group.seats.iter().find(|s| &s.seat_id == seat_id) {
                    self.observer.mark_group_seat_opened(&entry.session_id);
                }
            }
        }
        format!("bots/groups/open_seat:n={}", opened.seat_ids.len())
    }

    #[cfg(feature = "workspace")]
    fn summarize_group_record_reply(&mut self, method: &str, record: BotGroupRecord) -> String {
        if let Some(group) = &mut self.group {
            group.sync_from_record(&record, &mut self.canonical, &mut self.observer);
        }
        format!("{method}:members={}", record.members.len())
    }

    fn summarize_ok_reply(
        &mut self,
        client_slot: usize,
        client_id: u64,
        req_id: i64,
        method: &str,
        bind_slot: Option<usize>,
        result: &Value,
    ) -> String {
        if matches!(
            method,
            "session/open" | "session/reload" | "session/snapshot"
        ) && let Ok(snap) = serde_json::from_value::<Snapshot>(result.clone())
        {
            return self.summarize_snapshot_reply(
                client_slot,
                client_id,
                req_id,
                method,
                bind_slot,
                snap,
            );
        }
        #[cfg(feature = "workspace")]
        if method == "bots/groups/open_seat"
            && let Ok(opened) = serde_json::from_value::<BotGroupOpenSeatResult>(result.clone())
        {
            return self.summarize_group_open_seat_reply(opened);
        }
        #[cfg(feature = "workspace")]
        if matches!(
            method,
            "bots/groups/release_seat" | "bots/groups/keep_seat" | "bots/groups/set_model"
        ) && let Ok(record) = serde_json::from_value::<BotGroupRecord>(result.clone())
        {
            return self.summarize_group_record_reply(method, record);
        }
        method.to_owned()
    }

    fn process_notification(
        &mut self,
        client_slot: usize,
        client_id: u64,
        method: &str,
        params: &Value,
        later_thread_started: bool,
    ) {
        let tag = self.format_notification_tag(
            client_slot,
            client_id,
            method,
            params,
            later_thread_started,
        );
        self.trace
            .push(format!("note:C{client_slot}(c{client_id}):{tag}"));
    }

    fn format_notification_tag(
        &mut self,
        client_slot: usize,
        client_id: u64,
        method: &str,
        params: &Value,
        later_thread_started: bool,
    ) -> String {
        match method {
            "session/event" => self.format_session_event_tag(client_slot, client_id, params),
            "session/closed" => match serde_json::from_value::<SessionClosed>(params.clone()) {
                Ok(closed) => {
                    self.stats.background_closed_seen += 1;
                    self.observer.record_session_closed_notice(
                        self.step,
                        client_slot,
                        client_id,
                        &closed,
                        &self.server,
                        later_thread_started,
                    );
                    let label = self.canonical.label_for_thread(&closed.thread_id);
                    format!("closed:{label}:err={}", closed.error.is_some())
                }
                Err(_) => "closed:invalid".to_owned(),
            },
            "session/resync" => match serde_json::from_value::<SessionResync>(params.clone()) {
                Ok(resync) => {
                    self.observer
                        .record_session_resync_notice(client_id, &resync);
                    let label = self.canonical.label_for_thread(&resync.thread_id);
                    format!("resync:{label}:seq{}", resync.seq)
                }
                Err(_) => "resync:invalid".to_owned(),
            },
            #[cfg(feature = "workspace")]
            "bots/group_event" => self.handle_group_event_notice(params),
            other => other.to_owned(),
        }
    }

    #[cfg(feature = "workspace")]
    fn mark_group_turn_active(&mut self, op_key: (String, String), thread_id: &ThreadId) {
        let Some(gw) = &mut self.group else {
            return;
        };
        gw.active_ops.insert(op_key, thread_id.clone());
        self.observer.set_group_thread_active(thread_id, true);
        let will_switch = gw
            .seats
            .iter()
            .find(|s| &s.session_id == thread_id)
            .is_some_and(|s| {
                s.override_runtime
                    .as_ref()
                    .is_some_and(|rt| rt != &s.current_runtime)
            });
        if will_switch && gw.replacing_threads.insert(thread_id.clone()) {
            self.observer.mark_group_replacing_thread(thread_id, true);
        }
    }

    #[cfg(feature = "workspace")]
    fn mark_group_turn_inactive(
        &mut self,
        op_key: &(String, String),
        thread_id: &ThreadId,
        runtime: &str,
    ) {
        let Some(gw) = &mut self.group else {
            return;
        };
        gw.active_ops.remove(op_key);
        let still_active = gw.active_ops.values().any(|t| t == thread_id);
        if !still_active {
            self.observer.set_group_thread_active(thread_id, false);
            if gw.replacing_threads.remove(thread_id) {
                self.observer.mark_group_replacing_thread(thread_id, false);
            }
        }
        if let Some(seat) = gw.seats.iter_mut().find(|s| &s.session_id == thread_id) {
            seat.current_runtime = runtime.to_owned();
        }
    }

    #[cfg(feature = "workspace")]
    fn record_group_turn(&mut self, message_id: &str, turn: &BotGroupTurn) {
        if let Some(error) = &turn.error {
            self.observer
                .record_group_turn_error(self.step, &turn.session_id, error);
        }
        let op_key = (message_id.to_owned(), turn.operation_id.clone());
        let is_active = matches!(
            turn.status,
            BotGroupTurnStatus::Queued | BotGroupTurnStatus::Running
        );
        if is_active {
            self.mark_group_turn_active(op_key, &turn.session_id);
        } else {
            self.mark_group_turn_inactive(&op_key, &turn.session_id, &turn.runtime);
        }
    }

    #[cfg(feature = "workspace")]
    fn handle_group_message_upserted(&mut self, group: &BotGroupRecord, message: &BotGroupMessage) {
        if let Some(gw) = &mut self.group {
            gw.sync_from_record(group, &mut self.canonical, &mut self.observer);
        } else {
            return;
        }
        for turn in &message.turns {
            self.record_group_turn(&message.id, turn);
        }
    }

    #[cfg(feature = "workspace")]
    fn handle_group_event_notice(&mut self, params: &Value) -> String {
        let Ok(ev) = serde_json::from_value::<BotGroupEvent>(params.clone()) else {
            return "group_ev:invalid".to_owned();
        };
        let glabel = self.canonical.register_entity("G", &ev.group_id);
        match ev.event {
            BotGroupEventKind::GroupUpdated { group } => {
                if let Some(gw) = &mut self.group {
                    gw.sync_from_record(&group, &mut self.canonical, &mut self.observer);
                }
                format!("group_ev:{glabel}:updated:m{}", group.members.len())
            }
            BotGroupEventKind::MessageUpserted { group, message } => {
                self.handle_group_message_upserted(&group, &message);
                format!("group_ev:{glabel}:msg:t{}", message.turns.len())
            }
            BotGroupEventKind::GroupDeleted { .. } => format!("group_ev:{glabel}:deleted"),
        }
    }

    fn format_session_event_tag(
        &mut self,
        client_slot: usize,
        client_id: u64,
        params: &Value,
    ) -> String {
        let Ok(ev) = serde_json::from_value::<SessionEvent>(params.clone()) else {
            return "ev:invalid".to_owned();
        };
        if matches!(
            &ev.event.event,
            EventKind::ItemCompleted {
                item: Item::Known(KnownItem::UserMessage {
                    message_id: Some(_),
                    ..
                }),
                ..
            }
        ) {
            self.stats.message_ids_delivered += 1;
        }
        self.observer
            .record_session_event(self.step, client_slot, client_id, &ev, &self.server);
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
            ModelAction::SettleInFlight { pick } => {
                self.settle_one_in_flight(pick, gate).await;
            }
            ModelAction::Background(step) => {
                self.run_background_step(step, gate).await;
            }
            ModelAction::InjectOpenFailure { skip } => {
                lock(&self.fail).arm(skip);
                self.observer.record_open_failure_armed();
            }
        }
        self.drain_client_messages();
        self.observer.check_step(self.step, &self.server);
    }

    fn record_session_target_openness(&mut self, thread_id: &ThreadId) {
        if self.in_drain {
            return;
        }
        self.stats.total_session_actions += 1;
        let is_open = lock(&self.server.sessions)
            .get(thread_id)
            .is_some_and(|live| !live.shutdown.is_cancelled());
        if is_open {
            self.stats.actions_on_open_session += 1;
        }
    }

    fn execute_session_rpc(&mut self, rpc: SessionRpcAction) {
        match rpc {
            SessionRpcAction::OpenNew { client, slot } => {
                let params = json!({ "cwd": self.work_dir, "runtime": "fake" });
                if self.enqueue_rpc(
                    client,
                    "session/open",
                    params,
                    RequestKind::OpenNew,
                    Some(slot),
                    false,
                ) {
                    self.stats.open_new_sent += 1;
                }
            }
            SessionRpcAction::OpenPath {
                client,
                slot,
                with_resume,
                bad_model,
            } => self.enqueue_open_path(client, slot, with_resume, bad_model),
            SessionRpcAction::Close {
                client,
                slot,
                keep_running,
            } => self.enqueue_close(client, slot, keep_running),
            SessionRpcAction::Submit { client, slot, op } => self.enqueue_submit(client, slot, op),
            SessionRpcAction::Reload { client, slot } => self.enqueue_slot_rpc(
                client,
                slot,
                "session/reload",
                |thread_id| {
                    (
                        json!({ "thread_id": thread_id }),
                        RequestKind::Reload {
                            thread_id: thread_id.clone(),
                        },
                    )
                },
                |stats| stats.reload_sent += 1,
            ),
            SessionRpcAction::Snapshot { client, slot } => self.enqueue_slot_rpc(
                client,
                slot,
                "session/snapshot",
                |thread_id| {
                    (
                        json!({ "thread_id": thread_id }),
                        RequestKind::Snapshot {
                            thread_id: thread_id.clone(),
                        },
                    )
                },
                |stats| stats.snapshot_sent += 1,
            ),
            SessionRpcAction::Group(group_action) => {
                #[cfg(feature = "workspace")]
                self.execute_group_action(group_action);
                #[cfg(not(feature = "workspace"))]
                let _ = group_action;
            }
        }
    }

    fn enqueue_close(&mut self, client: usize, slot: usize, keep_running: bool) {
        let Some(thread_id) = self
            .slot_bindings
            .get(slot)
            .and_then(Option::as_ref)
            .map(|b| b.thread_id.clone())
        else {
            return;
        };
        let is_busy_open = lock(&self.server.sessions)
            .get(&thread_id)
            .is_some_and(|live| !live.shutdown.is_cancelled() && is_session_busy_or_waiting(live));
        self.record_session_target_openness(&thread_id);
        let params = json!({ "thread_id": thread_id, "keep_running": keep_running });
        if self.enqueue_rpc(
            client,
            "session/close",
            params,
            RequestKind::Close {
                thread_id,
                keep_running,
            },
            None,
            false,
        ) {
            self.stats.close_sent += 1;
            if keep_running && is_busy_open {
                self.stats.keep_running_on_busy += 1;
            }
        }
    }

    fn enqueue_submit(&mut self, client: usize, slot: usize, op: SubmitOpKind) {
        let Some(thread_id) = self
            .slot_bindings
            .get(slot)
            .and_then(Option::as_ref)
            .map(|b| b.thread_id.clone())
        else {
            return;
        };
        self.record_session_target_openness(&thread_id);
        let cur_runtime = lock(&self.server.sessions)
            .get(&thread_id)
            .map(|live| live.runtime.clone())
            .unwrap_or_else(|| "fake".to_owned());
        let built = build_submit_op(op, self.step, &cur_runtime);
        let is_switch = matches!(op, SubmitOpKind::SwitchRuntime { .. });
        let params = json!({ "thread_id": thread_id, "op": built });
        if self.enqueue_rpc(
            client,
            "session/submit",
            params,
            RequestKind::Submit { thread_id, op },
            None,
            false,
        ) {
            self.stats.submit_sent += 1;
            if is_switch {
                self.stats.switch_runtime_sent += 1;
            }
        }
    }

    fn enqueue_slot_rpc(
        &mut self,
        client: usize,
        slot: usize,
        method: &str,
        build: impl FnOnce(&ThreadId) -> (Value, RequestKind),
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
        self.record_session_target_openness(&thread_id);
        let (params, kind) = build(&thread_id);
        if self.enqueue_rpc(client, method, params, kind, None, false) {
            count(&mut self.stats);
        }
    }

    fn enqueue_open_path(
        &mut self,
        client: usize,
        slot: usize,
        with_resume: bool,
        bad_model: bool,
    ) {
        let Some(binding) = self
            .slot_bindings
            .get(slot)
            .and_then(Option::as_ref)
            .cloned()
        else {
            return;
        };
        self.record_session_target_openness(&binding.thread_id);
        let norm = normalize_path(&binding.path);
        let (mut params, resume) =
            if with_resume && let Some(cursor) = self.resume_cursors.get(&(client, norm)) {
                (
                    json!({
                        "path": binding.path,
                        "resume_token": cursor.token,
                        "since_seq": cursor.seq,
                    }),
                    Some((cursor.token.clone(), cursor.seq)),
                )
            } else {
                (json!({ "path": binding.path }), None)
            };
        if bad_model {
            params["model"] = json!("fake/nonexistent-model");
        }
        if self.enqueue_rpc(
            client,
            "session/open",
            params,
            RequestKind::OpenPath {
                path: binding.path,
                thread_id: Some(binding.thread_id),
                resume,
                bad_model,
            },
            None,
            false,
        ) {
            self.stats.open_path_sent += 1;
        }
    }

    #[cfg(feature = "workspace")]
    fn enqueue_group_send(&mut self, group_id: String, client: usize, seat: usize) {
        let Some(gw) = &mut self.group else {
            return;
        };
        let Some(entry) = gw.seat_at(seat).cloned() else {
            return;
        };
        let will_switch = entry
            .override_runtime
            .as_ref()
            .is_some_and(|rt| rt != &entry.current_runtime);
        if will_switch {
            gw.replacing_threads.insert(entry.session_id.clone());
        }
        let text = format!("@{} 任务-{}", entry.name, self.step);
        let params = json!({
            "group_id": group_id,
            "content": [{ "kind": "text", "text": text }]
        });
        if will_switch {
            self.observer
                .mark_group_replacing_thread(&entry.session_id, true);
        }
        if self.enqueue_rpc(
            client,
            "bots/groups/send",
            params,
            RequestKind::GroupSend {
                seat_id: entry.seat_id,
                thread_id: Some(entry.session_id),
            },
            None,
            entry.is_derived,
        ) {
            self.stats.group_send_sent += 1;
        }
    }

    #[cfg(feature = "workspace")]
    fn enqueue_group_viewer_open(&mut self, client: usize, seat: usize) {
        let Some(entry) = self.group.as_ref().and_then(|gw| gw.seat_at(seat).cloned()) else {
            return;
        };
        let params = json!({ "path": entry.session_path });
        if self.enqueue_rpc(
            client,
            "session/open",
            params,
            RequestKind::OpenPath {
                path: entry.session_path,
                thread_id: Some(entry.session_id),
                resume: None,
                bad_model: false,
            },
            None,
            entry.is_derived,
        ) {
            self.stats.group_viewer_open_sent += 1;
            self.stats.open_path_sent += 1;
        }
    }

    #[cfg(feature = "workspace")]
    fn enqueue_group_open_seat_fork(
        &mut self,
        group_id: String,
        client: usize,
        source_seat: usize,
        batch: bool,
    ) {
        let Some(entry) = self
            .group
            .as_ref()
            .and_then(|gw| gw.seat_at(source_seat).cloned())
        else {
            return;
        };
        let (params, requested_count) = if batch {
            (
                json!({
                    "group_id": group_id,
                    "kind": "batch",
                    "from_seat_id": entry.seat_id,
                    "briefs": [
                        format!("分叉甲-{}", self.step),
                        format!("分叉乙-{}", self.step)
                    ]
                }),
                2,
            )
        } else {
            (
                json!({
                    "group_id": group_id,
                    "kind": "fork",
                    "from_seat_id": entry.seat_id,
                    "brief": format!("分叉-{}", self.step)
                }),
                1,
            )
        };
        if self.enqueue_rpc(
            client,
            "bots/groups/open_seat",
            params,
            RequestKind::GroupOpenSeat {
                source_seat_id: Some(entry.seat_id),
                source_thread_id: Some(entry.session_id),
                requested_count,
            },
            None,
            entry.is_derived,
        ) {
            self.stats.group_seat_open_sent += 1;
        }
    }

    #[cfg(feature = "workspace")]
    fn enqueue_group_open_seat_cold(&mut self, group_id: String, client: usize, alt_runtime: bool) {
        let Some(gw) = &mut self.group else {
            return;
        };
        let cold_num = gw.next_cold_idx;
        gw.next_cold_idx += 1;
        let runtime = if alt_runtime {
            ALT_FAKE_RUNTIME
        } else {
            "fake"
        };
        let params = json!({
            "group_id": group_id,
            "kind": "cold",
            "name": format!("冷席-{cold_num}"),
            "brief": format!("冷启-{}", self.step),
            "runtime": runtime,
            "model": "fake-small",
        });
        if self.enqueue_rpc(
            client,
            "bots/groups/open_seat",
            params,
            RequestKind::GroupOpenSeat {
                source_seat_id: None,
                source_thread_id: None,
                requested_count: 1,
            },
            None,
            false,
        ) {
            self.stats.group_seat_open_sent += 1;
        }
    }

    #[cfg(feature = "workspace")]
    fn enqueue_group_release_seat(&mut self, group_id: String, client: usize, seat: usize) {
        let Some(entry) = self
            .group
            .as_ref()
            .and_then(|gw| gw.derived_or_seat_at(seat).cloned())
        else {
            return;
        };
        let params = json!({ "group_id": group_id, "seat_id": entry.seat_id });
        if self.enqueue_rpc(
            client,
            "bots/groups/release_seat",
            params,
            RequestKind::GroupReleaseSeat {
                seat_id: entry.seat_id,
                thread_id: Some(entry.session_id),
            },
            None,
            entry.is_derived,
        ) {
            self.stats.group_seat_release_sent += 1;
        }
    }

    #[cfg(feature = "workspace")]
    fn enqueue_group_keep_seat(&mut self, group_id: String, client: usize, seat: usize) {
        let Some(entry) = self
            .group
            .as_ref()
            .and_then(|gw| gw.derived_or_seat_at(seat).cloned())
        else {
            return;
        };
        let params = json!({ "group_id": group_id, "seat_id": entry.seat_id });
        self.enqueue_rpc(
            client,
            "bots/groups/keep_seat",
            params,
            RequestKind::GroupKeepSeat {
                seat_id: entry.seat_id,
            },
            None,
            entry.is_derived,
        );
    }

    #[cfg(feature = "workspace")]
    fn enqueue_group_set_model(
        &mut self,
        group_id: String,
        client: usize,
        seat: usize,
        alt_runtime: bool,
    ) {
        let Some(gw) = &mut self.group else {
            return;
        };
        let Some(entry) = gw.seat_at(seat).cloned() else {
            return;
        };
        let (runtime, model) = if alt_runtime {
            (ALT_FAKE_RUNTIME, "fake-small")
        } else {
            ("fake", "fake-model")
        };
        if let Some(s) = gw.seats.iter_mut().find(|s| s.seat_id == entry.seat_id) {
            s.override_runtime = Some(runtime.to_owned());
        }
        if runtime != entry.current_runtime
            && gw.active_ops.values().any(|t| t == &entry.session_id)
            && gw.replacing_threads.insert(entry.session_id.clone())
        {
            self.observer
                .mark_group_replacing_thread(&entry.session_id, true);
        }
        let params = json!({
            "group_id": group_id,
            "seat_id": entry.seat_id,
            "runtime": runtime,
            "model": model,
        });
        self.enqueue_rpc(
            client,
            "bots/groups/set_model",
            params,
            RequestKind::GroupSetModel {
                seat_id: entry.seat_id,
            },
            None,
            entry.is_derived,
        );
    }

    #[cfg(feature = "workspace")]
    fn execute_group_action(&mut self, action: GroupAction) {
        let Some(group_id) = self.group.as_ref().map(|gw| gw.group_id.clone()) else {
            return;
        };
        match action {
            GroupAction::SendTurn { client, seat } => {
                self.enqueue_group_send(group_id, client, seat);
            }
            GroupAction::ViewerOpenMember { client, seat } => {
                self.enqueue_group_viewer_open(client, seat);
            }
            GroupAction::OpenSeatFork {
                client,
                source_seat,
                batch,
            } => self.enqueue_group_open_seat_fork(group_id, client, source_seat, batch),
            GroupAction::OpenSeatCold {
                client,
                alt_runtime,
            } => self.enqueue_group_open_seat_cold(group_id, client, alt_runtime),
            GroupAction::ReleaseSeat { client, seat } => {
                self.enqueue_group_release_seat(group_id, client, seat);
            }
            GroupAction::KeepSeat { client, seat } => {
                self.enqueue_group_keep_seat(group_id, client, seat);
            }
            GroupAction::SetGroupModel {
                client,
                seat,
                alt_runtime,
            } => self.enqueue_group_set_model(group_id, client, seat, alt_runtime),
        }
    }

    async fn settle_one_in_flight(&mut self, pick: usize, gate: &mut BlockingGate) {
        let initial = self.in_flight.len();
        if initial == 0 {
            return;
        }
        for _ in 0..MAX_SETTLE_POLLS {
            if self.in_flight.len() < initial {
                break;
            }
            self.advance_in_flight(pick, gate).await;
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
        self.yield_tokio().await;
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
        self.in_drain = true;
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
        let (group_seat_dirs, expected_group_files) = self.group_file_expectations();
        self.observer.check_final(
            self.step,
            &self.server,
            &self.home_dir,
            self.in_flight.len(),
            &group_seat_dirs,
            &expected_group_files,
        );
    }

    fn group_file_expectations(&self) -> (Vec<PathBuf>, HashSet<PathBuf>) {
        #[cfg(feature = "workspace")]
        if let Some(gw) = &self.group {
            let work_session_dir = tiechui_session::session_dir(&self.home_dir, &self.work_dir)
                .ok()
                .map(|p| normalize_path(&p));
            let sessions_root = self.home_dir.join("sessions");
            let mut dirs = Vec::new();
            if let Ok(entries) = std::fs::read_dir(&sessions_root) {
                for entry in entries.flatten() {
                    let path = entry.path();
                    if path.is_dir() && Some(normalize_path(&path)) != work_session_dir {
                        dirs.push(path);
                    }
                }
            }
            dirs.sort();
            return (dirs, gw.expected_group_files.clone());
        }
        (Vec::new(), HashSet::new())
    }

    async fn settle_background_tasks(&mut self, gate: &mut BlockingGate) {
        let mut quiet_rounds = 0;
        for _ in 0..256 {
            let before = self.trace.len();
            self.yield_tokio().await;
            self.flush_blocking(gate).await;
            self.yield_tokio().await;
            let has_busy_or_closing = !lock(&self.server.opening).is_empty()
                || lock(&self.server.sessions).values().any(|live| {
                    live.shutdown.is_cancelled()
                        || live.has_in_flight_end_snapshots()
                        || is_session_busy_or_waiting(live)
                });
            #[cfg(feature = "workspace")]
            let has_group_work = self
                .group
                .as_ref()
                .is_some_and(|gw| !gw.active_ops.is_empty());
            #[cfg(not(feature = "workspace"))]
            let has_group_work = false;
            if has_busy_or_closing || has_group_work {
                self.advance_virtual_time(VIRTUAL_TICK_MS).await;
                quiet_rounds = 0;
            } else if self.trace.len() == before + 3 {
                quiet_rounds += 1;
                if quiet_rounds >= 1 {
                    break;
                }
            } else {
                quiet_rounds = 0;
            }
        }
    }
}

fn is_closed_followed_by_reopen(messages: &[(usize, u64, Value)], idx: usize) -> bool {
    let (_, cid, msg) = &messages[idx];
    if msg.get("method").and_then(Value::as_str) != Some("session/closed") {
        return false;
    }
    let Some(tid) = msg.pointer("/params/thread_id").and_then(Value::as_str) else {
        return false;
    };
    messages[idx + 1..].iter().any(|(_, later_cid, later_msg)| {
        *later_cid == *cid
            && later_msg.get("method").and_then(Value::as_str) == Some("session/event")
            && later_msg.pointer("/params/seq").and_then(Value::as_u64) == Some(1)
            && later_msg
                .pointer("/params/event/thread_id")
                .and_then(Value::as_str)
                == Some(tid)
            && later_msg
                .pointer("/params/event/event/kind")
                .and_then(Value::as_str)
                == Some("thread_started")
    })
}

#[cfg(feature = "workspace")]
struct SetupClient<'a> {
    server: &'a Arc<Server>,
    client_id: u64,
    out: &'a ClientOut,
    rx: &'a mut ClientRx,
    next_id: i64,
}

#[cfg(feature = "workspace")]
impl SetupClient<'_> {
    async fn call<T: serde::de::DeserializeOwned>(
        &mut self,
        method: &str,
        params: Value,
        gate: &mut BlockingGate,
    ) -> T {
        self.next_id += 1;
        let req_id = self.next_id;
        let server = self.server.clone();
        let out_clone = self.out.clone();
        let method_owned = method.to_owned();
        let client_id = self.client_id;
        let mut fut = Box::pin(async move {
            server
                .dispatch(
                    client_id,
                    out_clone.next_inbound_seq(),
                    &out_clone,
                    tiechui_protocol::rpc::Id::Number(req_id),
                    &method_owned,
                    params,
                )
                .await;
        });
        let flag = WakeFlag::new();
        loop {
            flag.take_ready();
            let waker = Waker::from(flag.clone());
            if matches!(
                tokio::task::unconstrained(PollOnce {
                    future: fut.as_mut(),
                    waker,
                })
                .await,
                Poll::Ready(())
            ) {
                break;
            }
            tokio::task::yield_now().await;
            gate.flush();
            tokio::task::yield_now().await;
        }
        while let Some(raw) = self.rx.try_recv() {
            let msg: Value = serde_json::from_str(&raw).expect("valid setup reply json");
            if msg.get("id").and_then(Value::as_i64) == Some(req_id) {
                assert!(
                    msg.get("error").is_none(),
                    "setup RPC {method} failed: {msg}"
                );
                return serde_json::from_value(msg["result"].clone())
                    .expect("deserialize setup RPC result");
            }
        }
        panic!("setup RPC {method} produced no reply");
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

fn build_submit_op(kind: SubmitOpKind, step: usize, current_runtime: &str) -> Op {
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
        SubmitOpKind::SwitchRuntime {
            to_alt,
            same_runtime_model,
        } => {
            if same_runtime_model {
                let model = if step.is_multiple_of(2) {
                    "fake-small"
                } else {
                    "fake-model"
                };
                Op::SwitchRuntime {
                    runtime: current_runtime.to_owned(),
                    model: Some(model.to_owned()),
                    thinking: None,
                    runtime_options: None,
                }
            } else {
                let target = if to_alt { ALT_FAKE_RUNTIME } else { "fake" };
                Op::SwitchRuntime {
                    runtime: target.to_owned(),
                    model: Some("fake-model".to_owned()),
                    thinking: None,
                    runtime_options: None,
                }
            }
        }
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

pub(super) struct SessionTemplate {
    work_dir: PathBuf,
    files: Vec<(ThreadId, PathBuf, PathBuf)>,
}

impl SessionTemplate {
    pub(super) fn create(root: &Path, count: usize) -> (tempfile::TempDir, Self) {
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

fn build_server(home: &Path, fail: Arc<Mutex<FailSchedule>>) -> Arc<Server> {
    let usage = Arc::new(crate::usage::UsageService::new(
        crate::usage::UsageScanPaths::from_home(home.to_path_buf()),
    ));
    let runtimes = Arc::new(
        Registry::new(
            vec![
                Arc::new(ModelFakeDriver::new("fake", "Fake", fail.clone())),
                Arc::new(ModelFakeDriver::new(ALT_FAKE_RUNTIME, "FakeAlt", fail)),
            ],
            Launch::default(),
        )
        .expect("build fake runtime registry"),
    );
    Server::with_limits_and_usage(home.to_path_buf(), ClientLimits::default(), usage, runtimes)
}

pub(super) fn run_actions_with_template(
    root: &Path,
    seed: u64,
    config: &SequenceConfig,
    actions: &[ModelAction],
    template: &SessionTemplate,
) -> RunReport {
    let run_dir = tempfile::tempdir_in(root).expect("create isolated sequence tempdir");
    let real_root_raw = run_dir.path().join("real_root");
    let real_home_raw = real_root_raw.join("home");
    std::fs::create_dir_all(&real_home_raw).expect("create real home");
    let real_root = normalize_path(&real_root_raw);
    let real_home = normalize_path(&real_home_raw);
    let symlink_home = config.use_symlink_home(seed);
    let seq_home = if symlink_home {
        #[cfg(unix)]
        {
            let link = run_dir.path().join("via_link");
            std::os::unix::fs::symlink(&real_root, &link).expect("create symlink parent");
            link.join("home")
        }
        #[cfg(not(unix))]
        {
            real_home.clone()
        }
    } else {
        real_home.clone()
    };

    let preseeded = template.materialize(&seq_home);
    let fail = Arc::new(Mutex::new(FailSchedule::default()));
    let server = build_server(&seq_home, fail.clone());

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .max_blocking_threads(1)
        .start_paused(true)
        .build()
        .expect("build deterministic tokio runtime");

    #[cfg(feature = "workspace")]
    let needs_group = config.use_group(seed)
        || actions
            .iter()
            .any(|a| matches!(a, ModelAction::Rpc(SessionRpcAction::Group(_))));

    let (trace, violations, stats) = rt.block_on(async {
        let mut gate = BlockingGate::acquire();
        let mut world = World::new(
            server.clone(),
            seq_home.clone(),
            &real_home,
            template.work_dir.clone(),
            fail,
            config,
            preseeded,
        );
        #[cfg(feature = "workspace")]
        if needs_group {
            world.setup_group(&mut gate).await;
        }
        for (i, &action) in actions.iter().enumerate() {
            world.step = i;
            world.execute_action(action, &mut gate).await;
        }
        world.drain_to_quiescence(seed, &mut gate).await;
        gate.release();
        server.shutdown_all().await;
        world
            .observer
            .check_post_shutdown(world.step + 1, &server, &world.home_dir);
        (world.trace, world.observer.violations, world.stats)
    });

    drop(rt);
    let digest = compute_digest(&trace);
    RunReport {
        trace,
        digest,
        violations,
        stats,
        symlink_home,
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
