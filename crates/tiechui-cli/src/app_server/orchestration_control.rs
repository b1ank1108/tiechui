use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use serde::Serialize;
use serde_json::json;
use tiechui_core::SubmissionReceipt;
use tiechui_protocol::{DEFAULT_RUNTIME, MessageId, Op, QueuedInputState, ThreadId, TurnId};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use super::bot_sessions::{ensure_target_open_at_path, find_session_file_sync};
use super::delivery::{SendPayload, active_turn_id};
use super::orchestration::to_compact_json;
use super::orchestration_access::AccessOutcome;
use super::orchestration_dispatch::{
    ControlAccess, ControlAction, SendPreparation, check_control_origin, core_model_id,
    load_caller_bot, prepare_send,
};
use super::projection::{Projection, active_runtime_subagent_ids, active_view_subagent_ids};
use super::{Live, ReplaceKeeper, Server, SessionConfigParams, lock, wait_projection};
use crate::session_tools::{SessionCaller, SessionSwitchRuntimeParams};

const STOP_WAIT: Duration = Duration::from_secs(5);

#[derive(Serialize)]
struct StopEntry {
    session_id: String,
    turn: bool,
    subagents: Vec<String>,
}

#[derive(Serialize)]
struct SessionStopResult {
    stopped: Vec<StopEntry>,
    withdrawn_messages: usize,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    still_running: Vec<StopEntry>,
}

#[derive(Serialize)]
pub(super) struct SwitchResult {
    session_id: String,
    runtime: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    model: Option<String>,
}

struct PendingStop {
    tid: ThreadId,
    live: Arc<Live>,
    turn: Option<TurnId>,
    subagents: Vec<String>,
    runtime_subagents: Vec<String>,
}

fn check_caller(
    server: &Server,
    caller: &SessionCaller,
    target_id: &str,
    verb: &str,
) -> Result<(ThreadId, Arc<Live>), String> {
    let tid = ThreadId(caller.session_id.clone());
    let live = server.live(&tid).map_err(|e| e.message)?;
    if target_id == caller.session_id {
        return Err(format!("refusing to {verb} current session {target_id}"));
    }
    Ok((tid, live))
}

pub(super) async fn exec_stop(
    server: &Arc<Server>,
    caller: &SessionCaller,
    target_id: &str,
    cascade: bool,
) -> Result<String, String> {
    let (caller_tid, _) = check_caller(server, caller, target_id, "stop")?;
    let target_tid = ThreadId(target_id.to_owned());
    let live = authorize_stop(server, caller, &target_tid).await?;
    let targets = collect_targets(server, &target_tid, live, cascade);
    let fut = run_stop(Arc::clone(server), caller_tid, target_tid, targets, cascade);
    let res = tokio::spawn(fut)
        .await
        .map_err(|e| format!("session_stop task failed: {e}"))?;
    to_compact_json(&res)
}

fn authorize_stop_sync(home: &Path, c: &SessionCaller, id: &str, open: bool) -> Result<(), String> {
    let _ = load_caller_bot(home, c.bot_id())?;
    if !open {
        let path = find_session_file_sync(home, id, &CancellationToken::new())?;
        if c.bot_id().is_none() {
            let hdr = tiechui_session::read_header(&path).map_err(|e| e.to_string())?;
            check_control_origin(c, hdr.origin.as_ref(), id)?;
        }
    }
    Ok(())
}

async fn authorize_stop(
    server: &Server,
    caller: &SessionCaller,
    target_tid: &ThreadId,
) -> Result<Option<Arc<Live>>, String> {
    let live = server.live(target_tid).ok();
    if caller.bot_id().is_none()
        && let Some(live) = live
    {
        check_control_origin(caller, live.origin.as_ref(), &target_tid.0)?;
        return Ok(Some(live));
    }
    let (home, c, id, open) = (
        server.home.clone(),
        caller.clone(),
        target_tid.0.clone(),
        live.is_some(),
    );
    tokio::task::spawn_blocking(move || authorize_stop_sync(&home, &c, &id, open))
        .await
        .map_err(|e| e.to_string())??;
    Ok(live)
}

struct StopTarget {
    tid: ThreadId,
    live: Arc<Live>,
    parent: Option<ThreadId>,
}

fn collect_direct_children(
    sessions: &HashMap<ThreadId, Arc<Live>>,
    parent: &ThreadId,
    seen: &mut HashSet<ThreadId>,
) -> Vec<StopTarget> {
    let mut kids: Vec<_> = sessions
        .iter()
        .filter(|(tid, l)| {
            !l.shutdown.is_cancelled()
                && !seen.contains(*tid)
                && l.origin.as_ref().is_some_and(|o| o.session_id == parent.0)
        })
        .map(|(t, l)| (t.clone(), Arc::clone(l)))
        .collect();
    kids.sort_by(|a, b| a.0.0.cmp(&b.0.0));
    kids.into_iter()
        .map(|(tid, live)| {
            seen.insert(tid.clone());
            StopTarget {
                tid,
                live,
                parent: Some(parent.clone()),
            }
        })
        .collect()
}

fn collect_targets(
    server: &Server,
    target: &ThreadId,
    live: Option<Arc<Live>>,
    cascade: bool,
) -> Vec<StopTarget> {
    let mut out: Vec<_> = live
        .filter(|l| !l.shutdown.is_cancelled())
        .map(|l| StopTarget {
            tid: target.clone(),
            live: l,
            parent: None,
        })
        .into_iter()
        .collect();
    if !cascade {
        return out;
    }
    let mut seen = HashSet::from([target.clone()]);
    let mut frontier = vec![target.clone()];
    let sessions = lock(&server.sessions);
    while !frontier.is_empty() {
        let mut next = Vec::new();
        for parent in &frontier {
            let kids = collect_direct_children(&sessions, parent, &mut seen);
            next.extend(kids.iter().map(|k| k.tid.clone()));
            out.extend(kids);
        }
        frontier = next;
    }
    out
}

async fn run_stop(
    server: Arc<Server>,
    caller: ThreadId,
    target: ThreadId,
    targets: Vec<StopTarget>,
    cascade: bool,
) -> SessionStopResult {
    let notices = &server.orchestration.notices;
    notices.cancel_for_caller(&target, &caller);
    let mut withdrawn_messages = 0;
    for item in &targets {
        let mut senders = vec![caller.0.as_str()];
        if let Some(parent) = &item.parent {
            notices.cancel_for_caller(&item.tid, &caller);
            notices.cancel_for_caller(&item.tid, parent);
            if parent != &caller {
                senders.push(parent.0.as_str());
            }
        }
        withdrawn_messages += withdraw_queued(&server, &item.live, &senders).await;
    }
    let mut pending = Vec::new();
    for item in targets {
        if let Some(p) = initiate_stop(&server, item.tid, item.live, cascade).await {
            pending.push(p);
        }
    }
    let deadline = Instant::now() + STOP_WAIT;
    let waits = pending.into_iter().map(|p| wait_stop(&server, p, deadline));
    let (mut stopped, mut still_running) = (Vec::new(), Vec::new());
    for (ended, running) in futures::future::join_all(waits).await {
        stopped.extend(ended);
        still_running.extend(running);
    }
    SessionStopResult {
        stopped,
        withdrawn_messages,
        still_running,
    }
}

async fn withdraw_queued(server: &Server, live: &Arc<Live>, senders: &[&str]) -> usize {
    if live.shutdown.is_cancelled() {
        return 0;
    }
    let prefixes: Vec<String> = senders
        .iter()
        .map(|s| SendPayload::caller_prefix(s))
        .collect();
    let (epoch, ids) = {
        let proj = lock(&live.projection);
        let (steer, follow, _) = proj.core().queue_state();
        let ids: Vec<MessageId> = steer
            .iter()
            .chain(follow)
            .filter(|e| {
                e.state == QueuedInputState::Queued
                    && e.client_id
                        .as_deref()
                        .is_some_and(|id| prefixes.iter().any(|p| id.starts_with(p)))
            })
            .map(|e| e.message_id.clone())
            .collect();
        (proj.epoch(), ids)
    };
    let mut count = 0;
    for message_id in ids {
        let res = server
            .submit_with_receipt(live, epoch, Op::DeleteQueued { message_id }, false)
            .await;
        if matches!(res, Ok((_, Some(SubmissionReceipt::QueueApplied)))) {
            count += 1;
        }
    }
    count
}

fn read_pending(tid: ThreadId, live: Arc<Live>, cascade: bool) -> (PendingStop, bool, Vec<String>) {
    let (turn, view, ext) = {
        let proj = lock(&live.projection);
        let core = proj.core();
        let (v, e) = if cascade {
            (
                active_view_subagent_ids(core),
                active_runtime_subagent_ids(core),
            )
        } else {
            (Vec::new(), Vec::new())
        };
        (active_turn_id(core).cloned(), v, e)
    };
    let mut subagents = view.clone();
    subagents.extend(ext.iter().filter(|id| !view.contains(id)).cloned());
    let send_idle = live.runtime == DEFAULT_RUNTIME || (turn.is_none() && !ext.is_empty());
    let p = PendingStop {
        tid,
        live,
        turn,
        subagents,
        runtime_subagents: ext,
    };
    (p, send_idle, view)
}

async fn initiate_stop(
    server: &Server,
    tid: ThreadId,
    live: Arc<Live>,
    cascade: bool,
) -> Option<PendingStop> {
    if live.shutdown.is_cancelled() {
        return None;
    }
    let (p, send_idle, view) = read_pending(tid, live, cascade);
    if send_idle {
        let _ = server.submit(&p.tid, Op::InterruptIdle).await;
    }
    if let Some(turn_id) = p.turn.clone() {
        let _ = server.submit(&p.tid, Op::Interrupt { turn_id }).await;
    }
    for id in view {
        let op = Op::CommandInput {
            name: "subagents".into(),
            data: json!({ "stop": id }),
        };
        let _ = server.submit(&p.tid, op).await;
    }
    server.orchestration.withdraw_access(&p.tid, None);
    (p.turn.is_some() || !p.subagents.is_empty()).then_some(p)
}

fn remaining_stop(proj: &Projection, p: &PendingStop) -> (bool, Vec<String>) {
    let core = proj.core();
    let running = p
        .turn
        .as_ref()
        .is_some_and(|t| active_turn_id(core) == Some(t));
    if p.subagents.is_empty() {
        return (running, Vec::new());
    }
    let active: HashSet<_> = active_view_subagent_ids(core)
        .into_iter()
        .chain(active_runtime_subagent_ids(core))
        .collect();
    let still = p
        .subagents
        .iter()
        .filter(|id| active.contains(*id))
        .cloned()
        .collect();
    (running, still)
}

async fn interrupt_ext_after_turn(server: &Server, p: &PendingStop, deadline: Instant) {
    let (Some(turn_id), false) = (p.turn.as_ref(), p.runtime_subagents.is_empty()) else {
        return;
    };
    let done = wait_projection(&p.live, |proj| active_turn_id(proj.core()) != Some(turn_id));
    if matches!(tokio::time::timeout_at(deadline, done).await, Ok(Ok(()))) {
        let still_ext = {
            let proj = lock(&p.live.projection);
            let core = proj.core();
            let active = active_runtime_subagent_ids(core);
            active_turn_id(core).is_none()
                && p.runtime_subagents.iter().any(|id| active.contains(id))
        };
        if still_ext {
            let _ = server.submit(&p.tid, Op::InterruptIdle).await;
        }
    }
}

async fn wait_stop(
    server: &Server,
    p: PendingStop,
    deadline: Instant,
) -> (Option<StopEntry>, Option<StopEntry>) {
    interrupt_ext_after_turn(server, &p, deadline).await;
    let done = wait_projection(&p.live, |proj| {
        let (running, still) = remaining_stop(proj, &p);
        !running && still.is_empty()
    });
    let closed = matches!(tokio::time::timeout_at(deadline, done).await, Ok(Err(_)));
    let (running, still) = if closed || p.live.shutdown.is_cancelled() {
        (false, Vec::new())
    } else {
        remaining_stop(&lock(&p.live.projection), &p)
    };
    let ended = p
        .subagents
        .iter()
        .filter(|id| !still.contains(id))
        .cloned()
        .collect();
    let make = |turn, subagents: Vec<String>| {
        (turn || !subagents.is_empty()).then(|| StopEntry {
            session_id: p.tid.0.clone(),
            turn,
            subagents,
        })
    };
    (
        make(p.turn.is_some() && !running, ended),
        make(running, still),
    )
}

pub(super) async fn exec_switch_runtime(
    server: &Arc<Server>,
    caller: &SessionCaller,
    params: SessionSwitchRuntimeParams,
) -> Result<String, String> {
    let (_, caller_live) = check_caller(server, caller, &params.session_id, "switch runtime of")?;
    let server_owned = Arc::clone(server);
    let caller_owned = caller.clone();
    let outcome = tokio::spawn(async move {
        run_switch_with_access(
            server_owned,
            caller_owned,
            caller_live,
            params,
            ControlAccess::CheckOrPrompt,
        )
        .await
    })
    .await
    .map_err(|e| format!("session_switch_runtime task failed: {e}"))??;
    outcome.into_tool_json()
}

pub(super) async fn run_switch_with_access(
    server: Arc<Server>,
    caller: SessionCaller,
    caller_live: Arc<Live>,
    params: SessionSwitchRuntimeParams,
    access: ControlAccess,
) -> Result<AccessOutcome<SwitchResult>, String> {
    let tid = ThreadId(params.session_id.clone());
    let action = ControlAction::SwitchRuntime(params.clone());
    let prep = match prepare_send(&server, &caller, &caller_live, action, access).await? {
        SendPreparation::Ready(prep) => prep,
        SendPreparation::Waiting(waiting) => return Ok(AccessOutcome::Waiting(waiting)),
    };
    let target_cwd = prep.target_cwd;
    let res = run_switch(server, tid, prep.target_path, params).await?;
    Ok(AccessOutcome::Done(res, target_cwd))
}

async fn run_switch(
    server: Arc<Server>,
    tid: ThreadId,
    path: PathBuf,
    p: SessionSwitchRuntimeParams,
) -> Result<SwitchResult, String> {
    let (_, opened) = ensure_target_open_at_path(&server, &tid, path).await?;
    let cfg = SessionConfigParams {
        model: p.model,
        thinking: p.thinking,
        runtime_options: p.runtime_options,
        mode: None,
    };
    let res = server
        .switch_runtime(None, ReplaceKeeper::Nobody, &tid, p.runtime, cfg)
        .await
        .map_err(|e| e.message);
    let current = server.live(&tid).map_err(|e| e.message);
    let out = match (res, &current) {
        (Ok(_), Ok(live)) => Ok(SwitchResult {
            session_id: tid.0.clone(),
            runtime: live.runtime.clone(),
            model: core_model_id(&live.runtime, lock(&live.projection).core()),
        }),
        (Err(e), _) => Err(e),
        (Ok(_), Err(e)) => Err(e.clone()),
    };
    if opened && let Ok(live) = current {
        server.arm_headless_idle_close(&tid, &live);
    }
    out
}

#[cfg(test)]
#[path = "orchestration_control_tests.rs"]
pub(super) mod tests;
