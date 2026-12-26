#![cfg(all(unix, feature = "workspace", feature = "fake-runtime"))]

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures::stream::BoxStream;
use serde_json::{Value, json};
use tiechui_model::{
    ModelCapabilities, ModelId, ModelRequest, Role, StopReason, StreamEvent,
    ToolCall as ModelToolCall, Usage,
};
use tiechui_module_api::async_trait;
use tiechui_protocol::app::{BotRecord, BotUpdateParams, LiveState};
use tiechui_protocol::{
    ApprovalDecision, ApprovalId, ApprovalRequest, BotAccessAction, BotAccessAnswer, BotAccessBot,
    BotAccessScope, BotProjectEntry, EventKind, Item, KnownItem, NotificationItem,
    NotificationOutcome, NotificationSource, Op, PERMISSION_MODE_EVENT, SessionStarted, ThreadId,
    Turn,
};
use tiechui_providers::{ModelProvider, ProviderError};
use tiechui_session::{SessionOrigin, SessionStore};
use tokio::sync::{Notify, watch};
use tokio_util::sync::CancellationToken;

use super::super::{
    ClientRequest, Live, Server,
    bot_sessions::{
        bot_permission_tests::{
            assert_refused_naming_both, codex_handshake_steps, codex_turn_done, install_fake_agy,
            install_fake_claude_script, install_fake_codex_script, open_live_with_mode,
            write_test_home,
        },
        find_session_file_sync, fold_snapshot_events,
    },
    bot_worktrees,
    bot_worktrees::bot_permission_tests::inner::read_worker_mode,
    delivery::tests::{
        InMemoryProvider, NativeAction, attach_in_memory_native_with, server_with_bin,
        setup_bin_env, submit_follow_up,
    },
    lock,
    orchestration::{
        KnownProject,
        tests::{Mcp, create_bot, grant_bot_project, lease_mcp, seed},
    },
    orchestration_control::tests::{claude_init, claude_turn},
    orchestration_notices::tests::{notices_of, wait_until},
    projection::Projection,
    wait_projection,
    worktree_tests::init_repo,
};
use crate::session_tools::{CallerKind, SessionCaller, register_native_session_tools};

pub(super) async fn wait_for(live: &Live, pred: impl FnMut(&Projection) -> bool) {
    wait_projection(live, pred).await.unwrap();
}

fn sync_projects(home: &Path, items: Value) {
    let synced: Vec<BotProjectEntry> = serde_json::from_value(items).unwrap();
    tiechui_workspace::sync_bot_projects(home, &synced, &BTreeMap::new()).unwrap();
}

pub(super) fn access_cards(live: &Live) -> Vec<(ApprovalId, ApprovalRequest)> {
    lock(&live.projection)
        .core()
        .snapshot()
        .into_iter()
        .filter_map(|e| match e.event {
            EventKind::ApprovalRequested {
                approval_id,
                request: req @ ApprovalRequest::BotAccess { .. },
                ..
            } => Some((approval_id, req)),
            _ => None,
        })
        .collect()
}

fn access_notices_in(turns: &[Turn]) -> Vec<NotificationItem> {
    notices_of(turns)
        .into_iter()
        .flat_map(|bg| bg.notifications)
        .filter(|n| n.source == NotificationSource::Access)
        .collect()
}

pub(super) fn access_notices(live: &Live) -> Vec<NotificationItem> {
    access_notices_in(lock(&live.projection).core().completed_turns())
}

pub(super) fn live_started(live: &Live) -> Vec<SessionStarted> {
    started_in_turns(&fold_snapshot_events(&lock(&live.projection).snapshot()))
}

fn started_in_turns(turns: &[Turn]) -> Vec<SessionStarted> {
    turns
        .iter()
        .flat_map(|t| t.items.iter().filter_map(SessionStarted::from_item))
        .collect()
}

fn codex_turns_script(thread: &str, turns: usize) -> Vec<Value> {
    let mut s = codex_handshake_steps(thread);
    for i in 1..=turns {
        let tid = format!("t{i}");
        s.extend([
            json!({"expect": {"method": "turn/start"}}),
            json!({"emit": {"id": "$id", "result": {"turn": {"id": &tid, "items": [], "status": "inProgress"}}}}),
            json!({"emit": {"method": "turn/started", "params": {"threadId": thread, "turn": {"id": &tid, "items": [], "status": "inProgress"}}}}),
            json!({"emit": {"method": "item/completed", "params": {"threadId": thread, "turnId": &tid, "item": {"type": "agentMessage", "id": format!("am{i}"), "text": "codex-ok"}}}}),
            codex_turn_done(thread, &tid),
        ]);
    }
    s
}

fn write_agy_turns(root: &Path, turns: usize) {
    let one = json!({"steps": [{"notify": {"params": {"update": {"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "agy-ok"}}}}} ]});
    let list: Vec<Value> = (0..turns).map(|_| one.clone()).collect();
    let sc = json!({"cliVersion": "1.5.14", "useGlobalTurnCounter": true, "turns": list});
    fs::write(root.join("agy-scenario.json"), sc.to_string()).unwrap();
}

pub(super) struct ToolOrAckProvider {
    pub(super) pending_call: Mutex<Option<ModelToolCall>>,
    pub(super) prompts: Mutex<Vec<String>>,
    pub(super) seen_tools: Mutex<Vec<String>>,
}

impl ToolOrAckProvider {
    pub(super) fn new() -> Arc<Self> {
        Arc::new(Self {
            pending_call: Mutex::new(None),
            prompts: Mutex::new(Vec::new()),
            seen_tools: Mutex::new(Vec::new()),
        })
    }
}

#[async_trait]
impl ModelProvider for ToolOrAckProvider {
    fn capabilities(&self, _: &ModelId) -> ModelCapabilities {
        ModelCapabilities {
            context_window: 128_000,
            max_output: 4096,
            reasoning: false,
            images: false,
        }
    }

    fn models(&self) -> Vec<ModelId> {
        vec![ModelId("m1".into())]
    }

    async fn stream(
        &self,
        req: ModelRequest,
        _: CancellationToken,
    ) -> Result<BoxStream<'static, Result<StreamEvent, ProviderError>>, ProviderError> {
        {
            let mut seen = lock(&self.seen_tools);
            if seen.is_empty() {
                *seen = req.tools.iter().map(|t| t.name.clone()).collect();
            }
        }
        let last_text = req
            .messages
            .last()
            .filter(|m| m.role == Role::User)
            .map(|m| {
                m.content
                    .iter()
                    .filter_map(|c| match c {
                        tiechui_model::Content::Text { text, .. } => Some(text.as_str()),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
                    .join("\n")
            })
            .unwrap_or_default();
        if !last_text.is_empty() {
            lock(&self.prompts).push(last_text.clone());
        }
        let events = if last_text == "run-tool"
            && let Some(call) = lock(&self.pending_call).take()
        {
            vec![
                Ok(StreamEvent::ContentComplete {
                    index: 0,
                    content: tiechui_model::Content::ToolCall(call),
                }),
                Ok(StreamEvent::Finish {
                    reason: StopReason::ToolUse,
                    usage: Usage::default(),
                }),
            ]
        } else {
            vec![
                Ok(StreamEvent::TextDelta {
                    index: 0,
                    delta: "ack".into(),
                }),
                Ok(StreamEvent::Finish {
                    reason: StopReason::EndTurn,
                    usage: Usage::default(),
                }),
            ]
        };
        Ok(Box::pin(futures::stream::iter(events)))
    }
}

pub(super) struct AccessEnv {
    _dir: tempfile::TempDir,
    pub(super) root: PathBuf,
    pub(super) home: PathBuf,
    pub(super) proj: PathBuf,
    pub(super) plain: PathBuf,
    pub(super) bin: PathBuf,
    pub(super) server: Arc<Server>,
}

impl AccessEnv {
    pub(super) fn new(host_mode: &str) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let home = root.join("home");
        let (proj, bin) = setup_bin_env(&root, &home);
        let plain = root.join("plain");
        init_repo(&proj);
        fs::create_dir_all(&plain).unwrap();
        write_test_home(&home, Some(host_mode));
        let claude_script: Vec<Value> = claude_init("claude-fake")
            .into_iter()
            .chain((1..=8).flat_map(|i| claude_turn(&format!("m{i}"), Some("claude-ok"))))
            .collect();
        install_fake_codex_script(&root, &bin, &codex_turns_script("thr-acc", 8));
        install_fake_claude_script(&root, &bin, &claude_script);
        install_fake_agy(&root, &bin);
        write_agy_turns(&root, 20);
        sync_projects(
            &home,
            json!([
                {"id": "p1", "name": "ProjA", "path": proj},
                {"id": "p2", "name": "Plain", "path": plain}
            ]),
        );
        let server = server_with_bin(&home, &bin);
        Self {
            _dir: dir,
            root,
            home,
            proj,
            plain,
            bin,
            server,
        }
    }

    pub(super) fn hold(&self, live: &Live) -> u64 {
        let (cid, _, _) = self.server.add_client();
        self.server.attach_holder(live, cid);
        cid
    }

    pub(super) async fn open_chui_bot(
        &self,
        bot: &BotRecord,
        mode: &str,
        hold: bool,
    ) -> (ThreadId, Arc<Live>, Arc<ToolOrAckProvider>) {
        let prov = ToolOrAckProvider::new();
        let (tid, live) = self
            .open_native_bot_with(bot, prov.clone(), mode, hold)
            .await;
        (tid, live, prov)
    }

    pub(super) async fn open_native_with_caller(
        &self,
        cwd: &Path,
        origin: Option<SessionOrigin>,
        kind: CallerKind,
        prov: Arc<dyn ModelProvider>,
        mode: &str,
        hold: bool,
    ) -> (ThreadId, Arc<Live>) {
        let cwd_owned = cwd.to_path_buf();
        let orch = self.server.orchestration.clone();
        let (tid, live) = attach_in_memory_native_with(
            &self.server,
            &self.home,
            cwd,
            prov,
            origin,
            None,
            move |sid, reg| {
                let caller = SessionCaller {
                    session_id: sid.into(),
                    cwd: cwd_owned,
                    kind,
                };
                register_native_session_tools(reg, orch, caller).unwrap();
                None
            },
        )
        .await;
        self.server.emit_synthetic_event(
            &tid,
            EventKind::Extension {
                name: PERMISSION_MODE_EVENT.into(),
                data: json!(mode),
            },
        );
        wait_for(&live, |p| {
            p.extension_data(PERMISSION_MODE_EVENT)
                .and_then(Value::as_str)
                == Some(mode)
        })
        .await;
        if hold {
            self.hold(&live);
        }
        (tid, live)
    }

    async fn open_native_bot_with(
        &self,
        bot: &BotRecord,
        prov: Arc<dyn ModelProvider>,
        mode: &str,
        hold: bool,
    ) -> (ThreadId, Arc<Live>) {
        self.open_native_with_caller(
            &bot.path,
            None,
            CallerKind::Bot {
                bot_id: bot.id.clone(),
            },
            prov,
            mode,
            hold,
        )
        .await
    }

    pub(super) async fn submit_answer(
        &self,
        tid: &ThreadId,
        approval_id: &ApprovalId,
        decision: ApprovalDecision,
    ) -> Result<(), tiechui_protocol::rpc::Error> {
        self.server
            .submit(
                tid,
                Op::ApprovalResponse {
                    approval_id: approval_id.clone(),
                    turn_id: None,
                    decision,
                },
            )
            .await
            .map(|_| ())
    }
}

pub(super) fn accept_decision(scope: BotAccessScope, mode: &str) -> ApprovalDecision {
    let ans = BotAccessAnswer {
        scope,
        permission_mode: mode.into(),
    };
    ApprovalDecision::Accept {
        content: Some(serde_json::to_value(ans).unwrap()),
    }
}

enum BotCaller<'a> {
    Native(&'a AccessEnv, ThreadId, Arc<Live>, Arc<ToolOrAckProvider>),
    External(ThreadId, Arc<Live>, Mcp<'a>),
}

impl<'a> BotCaller<'a> {
    fn tid(&self) -> &ThreadId {
        match self {
            Self::Native(_, tid, _, _) | Self::External(tid, _, _) => tid,
        }
    }

    fn live(&self) -> &Arc<Live> {
        match self {
            Self::Native(_, _, live, _) | Self::External(_, live, _) => live,
        }
    }

    async fn call(&self, name: &str, args: Value) -> Value {
        match self {
            Self::External(_, _, mcp) => mcp.ok(name, args).await.1,
            Self::Native(env, tid, live, prov) => {
                wait_for(live, |p| p.state() != LiveState::Running).await;
                let cid = format!("c-{}", tiechui_session::new_id());
                *lock(&prov.pending_call) = Some(ModelToolCall {
                    id: cid.clone(),
                    name: name.into(),
                    arguments: args,
                    opaque: None,
                });
                submit_follow_up(&env.server, tid, "run-tool").await;
                let find = |p: &Projection| {
                    p.core()
                        .completed_turns()
                        .iter()
                        .rev()
                        .flat_map(|t| &t.items)
                        .find_map(|i| match i {
                            Item::Known(KnownItem::ToolResult {
                                call_id,
                                output,
                                is_error,
                                ..
                            }) if call_id.0 == cid => {
                                assert!(!is_error, "{name} failed: {output}");
                                output["content"][0]["text"].as_str().map(str::to_owned)
                            }
                            _ => None,
                        })
                };
                wait_for(live, |p| {
                    find(p).is_some() && p.state() != LiveState::Running
                })
                .await;
                serde_json::from_str(&find(&lock(&live.projection)).unwrap()).unwrap()
            }
        }
    }
}

async fn open_bot_caller<'a>(
    env: &'a AccessEnv,
    bot: &BotRecord,
    rt: &str,
    mode: &str,
) -> BotCaller<'a> {
    if rt == "chui" {
        let (tid, live, prov) = env.open_chui_bot(bot, mode, true).await;
        return BotCaller::Native(env, tid, live, prov);
    }
    let (tid, live) = open_live_with_mode(&env.server, Some(rt), bot.path.clone(), mode).await;
    env.hold(&live);
    let tok = env.server.builtin_mcp.lease_token(&tid).unwrap();
    BotCaller::External(tid, live, Mcp::from_token(&env.server, tok))
}

async fn assert_refuse_flow(env: &AccessEnv, caller: &BotCaller<'_>, bot: &BotRecord, args: Value) {
    let res = caller.call("session_start", args).await;
    assert_eq!(res["status"], json!("waiting_for_user"), "{res}");
    assert_eq!(res["project"], json!("ProjA"));
    let note = res["note"].as_str().unwrap();
    assert!(
        note.contains("notification") && note.contains("turn"),
        "{note}"
    );

    let cards = access_cards(caller.live());
    assert_eq!(cards.len(), 1);
    let (aid, req) = &cards[0];
    assert_eq!(
        *req,
        ApprovalRequest::BotAccess {
            bots: vec![BotAccessBot {
                id: bot.id.clone(),
                name: bot.name.clone(),
            }],
            action: BotAccessAction::Start,
            project: "ProjA".into(),
            project_path: env.proj.display().to_string(),
            subject: "Check Readme".into(),
            modes: vec!["rules".into(), "auto".into()],
        }
    );

    env.submit_answer(
        caller.tid(),
        aid,
        ApprovalDecision::Deny {
            reason: Some("not now".into()),
        },
    )
    .await
    .unwrap();
    wait_until(|| access_notices(caller.live()).len() == 1, "refuse notice").await;
    let n = &access_notices(caller.live())[0];
    assert_eq!(
        (&*n.task_id, n.name.as_deref(), n.outcome, &*n.summary),
        (
            &*aid.0,
            Some("ProjA"),
            NotificationOutcome::Stopped,
            "not now"
        )
    );
    assert!(n.detail.is_none());
    assert!(live_started(caller.live()).is_empty());
    assert!(
        tiechui_workspace::list_bot_project_grants(&env.home, &bot.id)
            .unwrap()
            .is_empty()
    );
    if let BotCaller::Native(_, _, _, prov) = caller {
        let last = lock(&prov.prompts).last().cloned().unwrap();
        assert!(
            last.contains("tool: session_start")
                && last.contains("project: ProjA")
                && last.contains("outcome: stopped")
                && last.contains("reason: not now"),
            "{last}"
        );
    }
}

async fn assert_once_and_project_flows(
    env: &AccessEnv,
    caller: &BotCaller<'_>,
    bot: &BotRecord,
    args: Value,
) {
    let res2 = caller.call("session_start", args.clone()).await;
    assert_eq!(res2["status"], json!("waiting_for_user"));
    let aid2 = access_cards(caller.live())[0].0.clone();
    env.submit_answer(
        caller.tid(),
        &aid2,
        accept_decision(BotAccessScope::Once, "rules"),
    )
    .await
    .unwrap();
    wait_until(|| access_notices(caller.live()).len() == 2, "once notice").await;
    let n1 = &access_notices(caller.live())[1];
    assert_eq!(
        (&*n1.task_id, n1.outcome, &*n1.summary),
        (&*aid2.0, NotificationOutcome::Completed, "")
    );
    assert!(n1.detail.is_none());
    wait_until(|| live_started(caller.live()).len() == 1, "started 1").await;
    let s1 = live_started(caller.live())[0].session_id.0.clone();
    assert!(find_session_file_sync(&env.home, &s1, &CancellationToken::new()).is_ok());
    assert_eq!(
        tiechui_workspace::bot_session_grant(&env.home, &bot.id, &s1).unwrap(),
        Some("rules".into())
    );
    assert!(
        tiechui_workspace::list_bot_project_grants(&env.home, &bot.id)
            .unwrap()
            .is_empty()
    );

    let res3 = caller.call("session_start", args.clone()).await;
    assert_eq!(res3["status"], json!("waiting_for_user"));
    let aid3 = access_cards(caller.live())[0].0.clone();
    env.submit_answer(
        caller.tid(),
        &aid3,
        accept_decision(BotAccessScope::Project, "auto"),
    )
    .await
    .unwrap();
    wait_until(
        || access_notices(caller.live()).len() == 3,
        "project notice",
    )
    .await;
    wait_until(|| live_started(caller.live()).len() == 2, "started 2").await;
    let s2 = live_started(caller.live())[1].session_id.0.clone();
    assert!(find_session_file_sync(&env.home, &s2, &CancellationToken::new()).is_ok());
    assert_eq!(
        tiechui_workspace::bot_project_grant(&env.home, &bot.id, &env.proj).unwrap(),
        Some("auto".into())
    );

    let targets = caller.call("session_targets", json!({})).await;
    let ps = targets["projects"].as_array().unwrap();
    let pa = ps.iter().find(|p| p["name"] == "ProjA").unwrap();
    let pl = ps.iter().find(|p| p["name"] == "Plain").unwrap();
    assert_eq!(pa["access"], json!("auto"));
    assert!(pl.get("access").is_none());

    let direct = caller.call("session_start", args).await;
    assert!(direct["session_id"].as_str().is_some(), "{direct}");
    assert!(access_cards(caller.live()).is_empty());
    assert_eq!(access_notices(caller.live()).len(), 3);
}

async fn run_card_lifecycle_for_runtime(caller_rt: &str) {
    let env = AccessEnv::new("auto");
    let bot = create_bot(&env.server, &format!("Card-{caller_rt}"));
    let caller = open_bot_caller(&env, &bot, caller_rt, "yolo").await;
    let target_rt = if caller_rt == "agy" { "codex" } else { "agy" };

    let initial_targets = caller.call("session_targets", json!({})).await;
    assert!(
        initial_targets["projects"]
            .as_array()
            .unwrap()
            .iter()
            .all(|p| p.get("access").is_none())
    );

    let args = json!({
        "project": "ProjA",
        "prompt": "inspect readme",
        "title": "Check Readme",
        "runtime": target_rt,
        "worktree": false,
    });
    assert_refuse_flow(&env, &caller, &bot, args.clone()).await;
    assert_once_and_project_flows(&env, &caller, &bot, args).await;

    let (ord_id, _) = open_live_with_mode(&env.server, None, env.proj.clone(), "rules").await;
    let (ord_mcp, _lo) = lease_mcp(&env.server, &ord_id.0, &env.proj);
    let ord_targets = ord_mcp.ok("session_targets", json!({})).await.1;
    assert!(
        ord_targets["projects"]
            .as_array()
            .unwrap()
            .iter()
            .all(|p| p.get("access").is_none())
    );
    env.server.shutdown_all().await;
}

#[tokio::test]
async fn bot_access_card_chui() {
    run_card_lifecycle_for_runtime("chui").await;
}

#[tokio::test]
async fn bot_access_card_codex() {
    run_card_lifecycle_for_runtime("codex").await;
}

#[tokio::test]
async fn bot_access_card_claude() {
    run_card_lifecycle_for_runtime("claude").await;
}

#[tokio::test]
async fn bot_access_card_agy() {
    run_card_lifecycle_for_runtime("agy").await;
}

#[tokio::test]
async fn bot_access_card_join_continue_invalid_corrupt_and_texts() {
    let env = AccessEnv::new("auto");
    let bot1 = create_bot(&env.server, "JoinBot1");
    let bot2 = create_bot(&env.server, "JoinBot2");
    let (s1, l1, _) = env.open_chui_bot(&bot1, "yolo", true).await;
    let (s2, l2, _) = env.open_chui_bot(&bot1, "yolo", true).await;
    let (s3, l3, _) = env.open_chui_bot(&bot2, "yolo", true).await;
    let (m1, _l1) = lease_mcp(&env.server, &s1.0, &bot1.path);
    let (m2, _l2) = lease_mcp(&env.server, &s2.0, &bot1.path);
    let (m3, _l3) = lease_mcp(&env.server, &s3.0, &bot2.path);

    let same =
        json!({"project": "ProjA", "prompt": "equal call", "runtime": "agy", "worktree": false});
    let r1 = m1.ok("session_start", same.clone()).await.1;
    let r2 = m1.ok("session_start", same).await.1;
    assert_eq!(r1, r2);
    assert_eq!(access_cards(&l1).len(), 1);
    let c1_id = access_cards(&l1)[0].0.clone();

    assert_invalid_answers_keep_card(&env, &s1, &l1, &c1_id).await;

    let diff_prompt =
        json!({"project": "ProjA", "prompt": "second call", "runtime": "agy", "worktree": false});
    let other_proj =
        json!({"project": "Plain", "prompt": "plain call", "runtime": "agy", "worktree": false});
    let _ = m1.ok("session_start", diff_prompt.clone()).await;
    let _ = m1.ok("session_start", other_proj).await;
    let _ = m2.ok("session_start", diff_prompt.clone()).await;
    let _ = m3.ok("session_start", diff_prompt).await;
    assert_eq!(access_cards(&l1).len(), 3);
    assert_eq!(access_cards(&l2).len(), 1);
    assert_eq!(access_cards(&l3).len(), 1);

    env.submit_answer(
        &s1,
        &c1_id,
        accept_decision(BotAccessScope::Project, "auto"),
    )
    .await
    .unwrap();
    wait_until(|| access_notices(&l1).len() == 2, "s1 both ProjA cards").await;
    wait_until(|| access_notices(&l2).len() == 1, "s2 ProjA card").await;
    wait_until(
        || live_started(&l1).len() == 2 && live_started(&l2).len() == 1,
        "3 started",
    )
    .await;
    assert_eq!(access_cards(&l1).len(), 1, "Plain card must stay waiting");
    assert_eq!(
        access_cards(&l3).len(),
        1,
        "other Bot card must stay waiting"
    );

    let plain_id = access_cards(&l1)[0].0.clone();
    env.submit_answer(&s1, &plain_id, ApprovalDecision::Decline)
        .await
        .unwrap();
    wait_until(|| access_notices(&l1).len() == 3, "decline notice").await;
    assert_eq!(access_notices(&l1)[2].outcome, NotificationOutcome::Stopped);

    let cancel_call =
        json!({"project": "Plain", "prompt": "cancel call", "runtime": "agy", "worktree": false});
    let _ = m1.ok("session_start", cancel_call).await;
    let cancel_id = access_cards(&l1)[0].0.clone();
    env.submit_answer(&s1, &cancel_id, ApprovalDecision::Cancel)
        .await
        .unwrap();
    wait_until(|| access_notices(&l1).len() == 4, "cancel notice").await;
    assert_eq!(access_notices(&l1)[3].outcome, NotificationOutcome::Stopped);

    assert_corrupt_grants_and_rollback(&env, &s3, &l3, &m3).await;
    assert_bot_managed_texts(&env, &bot1);
    env.server.shutdown_all().await;
}

async fn assert_invalid_answers_keep_card(
    env: &AccessEnv,
    tid: &ThreadId,
    live: &Live,
    aid: &ApprovalId,
) {
    let invalid_decisions = [
        ApprovalDecision::AllowOnce,
        ApprovalDecision::AllowSession {
            both_directions: false,
        },
        ApprovalDecision::Accept { content: None },
        ApprovalDecision::Accept {
            content: Some(json!({"bad": true})),
        },
        accept_decision(BotAccessScope::Once, "yolo"),
        accept_decision(BotAccessScope::Project, "yolo"),
    ];
    for dec in invalid_decisions {
        let err = env.submit_answer(tid, aid, dec).await.unwrap_err();
        assert_eq!(err.code, -32602, "{err:?}");
        assert_eq!(access_cards(live).len(), 1);
    }
}

async fn assert_corrupt_grants_and_rollback(
    env: &AccessEnv,
    tid: &ThreadId,
    live: &Live,
    mcp: &Mcp<'_>,
) {
    let grants_path = tiechui_workspace::bot_grants_file_path(&env.home).unwrap();
    let saved = fs::read(&grants_path).unwrap();
    fs::write(&grants_path, b"{not valid json").unwrap();

    let err = mcp
        .err(
            "session_start",
            json!({"project": "Plain", "prompt": "corrupt", "worktree": false}),
        )
        .await;
    assert!(err.contains("grants.json"), "{err}");
    assert_eq!(access_cards(live).len(), 1);

    let (ord_id, _) = open_live_with_mode(&env.server, None, env.proj.clone(), "rules").await;
    let (ord_mcp, _lo) = lease_mcp(&env.server, &ord_id.0, &env.proj);
    let ord_ok = ord_mcp
        .ok(
            "session_start",
            json!({"prompt": "ord ok", "runtime": "agy", "worktree": false}),
        )
        .await
        .1;
    assert!(ord_ok["session_id"].as_str().is_some());

    let c_id = access_cards(live)[0].0.clone();
    env.submit_answer(tid, &c_id, accept_decision(BotAccessScope::Once, "rules"))
        .await
        .unwrap();
    wait_until(
        || !access_notices(live).is_empty(),
        "failed notice on corrupt once",
    )
    .await;
    assert_eq!(access_notices(live)[0].outcome, NotificationOutcome::Failed);
    assert!(live_started(live).is_empty());
    assert!(access_cards(live).is_empty());
    fs::write(&grants_path, saved).unwrap();
}

fn assert_bot_managed_texts(env: &AccessEnv, bot: &BotRecord) {
    let ctx = tiechui_workspace::load_bot_prompt_context(&env.home, &bot.path)
        .unwrap()
        .unwrap();
    let frag = ctx.render_fragments().join("\n\n");
    let agents = fs::read_to_string(bot.path.join("AGENTS.md")).unwrap();
    for text in [frag, agents] {
        assert!(
            text.contains("waiting_for_user")
                && text.contains("不要重试")
                && text.contains("session_start")
                && text.contains("session_send")
                && text.contains("session_switch_runtime"),
            "{text}"
        );
    }
}

struct ModeCase {
    grant: Option<&'static str>,
    bot_mode: &'static str,
    host_default: &'static str,
    answer: Option<(BotAccessScope, &'static str)>,
    host_after_card: Option<&'static str>,
    want_modes: &'static [&'static str],
    want_started: &'static str,
}

async fn run_mode_case(env: &AccessEnv, idx: usize, c: &ModeCase) {
    write_test_home(&env.home, Some(c.host_default));
    let bot = create_bot(&env.server, &format!("ModeBot-{idx}"));
    if let Some(grant) = c.grant {
        tiechui_workspace::set_bot_project_grant(&env.home, &bot.id, &env.proj, Some(grant))
            .unwrap();
    }
    let (tid, live, _) = env.open_chui_bot(&bot, c.bot_mode, true).await;
    let (mcp, _l) = lease_mcp(&env.server, &tid.0, &bot.path);
    let args = json!({"project": "ProjA", "prompt": format!("m-{idx}"), "runtime": "agy", "worktree": false});
    let res = mcp.ok("session_start", args).await.1;
    let worker_id = if let Some((scope, chosen)) = c.answer {
        assert_eq!(res["status"], json!("waiting_for_user"), "case {idx}");
        let (aid, req) = access_cards(&live).remove(0);
        let ApprovalRequest::BotAccess { modes, .. } = req else {
            panic!("expected BotAccess");
        };
        assert_eq!(modes, c.want_modes, "case {idx}");
        if let Some(after) = c.host_after_card {
            write_test_home(&env.home, Some(after));
        }
        env.submit_answer(&tid, &aid, accept_decision(scope, chosen))
            .await
            .unwrap();
        wait_until(|| live_started(&live).len() == 1, "mode worker started").await;
        let wid = live_started(&live)[0].session_id.clone();
        if scope == BotAccessScope::Once {
            assert_eq!(
                tiechui_workspace::bot_session_grant(&env.home, &bot.id, &wid.0).unwrap(),
                Some(c.want_started.to_owned()),
                "case {idx} session grant"
            );
        }
        wid
    } else {
        assert!(access_cards(&live).is_empty(), "case {idx}");
        ThreadId(res["session_id"].as_str().unwrap().into())
    };
    let path = find_session_file_sync(&env.home, &worker_id.0, &CancellationToken::new()).unwrap();
    let store = SessionStore::open_read_only(&path, &CancellationToken::new()).unwrap();
    let stored = tiechui_session::stored_permission_mode(&store);
    let actual = match stored {
        Some(m) => m.to_owned(),
        None => read_worker_mode(&env.server, &worker_id).await,
    };
    assert_eq!(actual, c.want_started, "case {idx}");
    env.server.force_close(&tid).await;
}

#[tokio::test]
async fn bot_access_mode_table_prechecks_and_changed_situation() {
    let env = AccessEnv::new("yolo");
    let cases = [
        ModeCase {
            grant: Some("rules"),
            bot_mode: "yolo",
            host_default: "yolo",
            answer: None,
            host_after_card: None,
            want_modes: &[],
            want_started: "rules",
        },
        ModeCase {
            grant: Some("yolo"),
            bot_mode: "auto",
            host_default: "yolo",
            answer: None,
            host_after_card: None,
            want_modes: &[],
            want_started: "auto",
        },
        ModeCase {
            grant: Some("yolo"),
            bot_mode: "yolo",
            host_default: "rules",
            answer: None,
            host_after_card: None,
            want_modes: &[],
            want_started: "rules",
        },
        ModeCase {
            grant: None,
            bot_mode: "rules",
            host_default: "yolo",
            answer: Some((BotAccessScope::Once, "rules")),
            host_after_card: None,
            want_modes: &["rules"],
            want_started: "rules",
        },
        ModeCase {
            grant: None,
            bot_mode: "yolo",
            host_default: "yolo",
            answer: Some((BotAccessScope::Once, "auto")),
            host_after_card: None,
            want_modes: &["rules", "auto", "yolo"],
            want_started: "auto",
        },
        ModeCase {
            grant: None,
            bot_mode: "yolo",
            host_default: "yolo",
            answer: Some((BotAccessScope::Once, "yolo")),
            host_after_card: Some("auto"),
            want_modes: &["rules", "auto", "yolo"],
            want_started: "auto",
        },
        ModeCase {
            grant: None,
            bot_mode: "yolo",
            host_default: "auto",
            answer: Some((BotAccessScope::Project, "rules")),
            host_after_card: None,
            want_modes: &["rules", "auto"],
            want_started: "rules",
        },
    ];
    for (idx, case) in cases.iter().enumerate() {
        run_mode_case(&env, idx, case).await;
    }

    assert_prechecks_and_removed_project(&env).await;
    env.server.shutdown_all().await;
}

async fn assert_prechecks_and_removed_project(env: &AccessEnv) {
    write_test_home(&env.home, Some("yolo"));
    let bot = create_bot(&env.server, "PrecheckBot");
    let (tid, live, _) = env.open_chui_bot(&bot, "yolo", true).await;
    let (mcp, _l) = lease_mcp(&env.server, &tid.0, &bot.path);

    for (args, needle) in [
        (
            json!({"project": "NoSuchProj", "prompt": "x"}),
            "session_targets",
        ),
        (
            json!({"project": "Plain", "prompt": "x", "worktree": true}),
            "Git",
        ),
        (
            json!({"project": "ProjA", "prompt": "x", "runtime": "no-such-rt"}),
            "unknown",
        ),
        (json!({"prompt": "missing project"}), "project"),
    ] {
        let err = mcp.err("session_start", args).await;
        assert!(err.contains(needle), "{err}");
        assert!(access_cards(&live).is_empty());
    }

    let w1 = mcp
        .ok(
            "session_start",
            json!({"project": "ProjA", "prompt": "vanish-once", "runtime": "agy", "worktree": false}),
        )
        .await
        .1;
    let w2 = mcp
        .ok(
            "session_start",
            json!({"project": "ProjA", "prompt": "vanish-proj", "runtime": "agy", "worktree": false}),
        )
        .await
        .1;
    assert_eq!(w1["status"], json!("waiting_for_user"));
    assert_eq!(w2["status"], json!("waiting_for_user"));
    let cards = access_cards(&live);
    assert_eq!(cards.len(), 2);

    sync_projects(&env.home, json!([]));
    env.submit_answer(
        &tid,
        &cards[0].0,
        accept_decision(BotAccessScope::Once, "rules"),
    )
    .await
    .unwrap();
    env.submit_answer(
        &tid,
        &cards[1].0,
        accept_decision(BotAccessScope::Project, "rules"),
    )
    .await
    .unwrap();
    wait_until(
        || access_notices(&live).len() == 2,
        "failed notices after removal",
    )
    .await;
    for notice in access_notices(&live) {
        assert_eq!(notice.outcome, NotificationOutcome::Failed);
        assert!(notice.summary.contains("session_targets"), "{notice:?}");
    }
    assert!(
        access_cards(&live).is_empty(),
        "must never raise a second card"
    );
    assert!(live_started(&live).is_empty());
}

async fn assert_no_access_notice(live: &Live, expected: usize) {
    tokio::time::sleep(Duration::from_millis(650)).await;
    assert_eq!(access_notices(live).len(), expected);
}

#[tokio::test]
async fn bot_access_withdraw_stop_close_delete_reload_and_headless() {
    let env = AccessEnv::new("auto");
    let bot = create_bot(&env.server, "WithdrawBot");
    let stop_bot = create_bot(&env.server, "StopperBot");
    let (stopper_id, _) =
        open_live_with_mode(&env.server, None, stop_bot.path.clone(), "yolo").await;
    let (stopper_mcp, _ls) = lease_mcp(&env.server, &stopper_id.0, &stop_bot.path);

    assert_withdraw_idle_and_running_stop(&env, &bot).await;
    assert_withdraw_session_stop_and_send_interrupt(&env, &bot, &stopper_mcp).await;
    assert_withdraw_close_and_delete(&env, &bot).await;
    assert_reload_keeps_card_and_headless_waits(&env, &bot).await;
    env.server.shutdown_all().await;
}

async fn assert_withdraw_idle_and_running_stop(env: &AccessEnv, bot: &BotRecord) {
    let prov = InMemoryProvider::new(vec![]);
    let (tid, live) = env
        .open_native_bot_with(bot, prov.clone(), "yolo", true)
        .await;
    let (mcp, _l) = lease_mcp(&env.server, &tid.0, &bot.path);
    let args =
        json!({"project": "ProjA", "prompt": "idle-stop", "runtime": "agy", "worktree": false});
    assert_eq!(
        mcp.ok("session_start", args.clone()).await.1["status"],
        json!("waiting_for_user")
    );
    assert_eq!(access_cards(&live).len(), 1);
    env.server.submit(&tid, Op::InterruptIdle).await.unwrap();
    wait_for(&live, |p| !p.has_pending_approval()).await;
    assert_no_access_notice(&live, 0).await;

    let (entered, release) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    prov.push(NativeAction::WaitAndText(entered.clone(), release, "never"));
    submit_follow_up(&env.server, &tid, "hold running").await;
    entered.notified().await;
    assert_eq!(
        mcp.ok("session_start", args).await.1["status"],
        json!("waiting_for_user")
    );
    assert_eq!(access_cards(&live).len(), 1);
    let turn_id = lock(&live.projection)
        .core()
        .open_turn_events()
        .iter()
        .find_map(|e| match &e.event {
            EventKind::TurnStarted { turn } => Some(turn.id.clone()),
            _ => None,
        })
        .unwrap();
    env.server
        .submit(&tid, Op::Interrupt { turn_id })
        .await
        .unwrap();
    wait_for(&live, |p| {
        !p.has_pending_approval() && p.state() == LiveState::Idle
    })
    .await;
    assert_no_access_notice(&live, 0).await;
    env.server.force_close(&tid).await;
}

async fn assert_withdraw_session_stop_and_send_interrupt(
    env: &AccessEnv,
    bot: &BotRecord,
    stopper: &Mcp<'_>,
) {
    let (ext_id, ext_live) =
        open_live_with_mode(&env.server, Some("codex"), bot.path.clone(), "auto").await;
    env.hold(&ext_live);
    let ext_mcp = Mcp::from_token(
        &env.server,
        env.server.builtin_mcp.lease_token(&ext_id).unwrap(),
    );
    let args =
        json!({"project": "ProjA", "prompt": "idle-ext", "runtime": "agy", "worktree": false});
    assert_eq!(
        ext_mcp.ok("session_start", args).await.1["status"],
        json!("waiting_for_user")
    );
    assert_eq!(access_cards(&ext_live).len(), 1);
    let stopped = stopper
        .ok("session_stop", json!({"session_id": &ext_id.0}))
        .await
        .1;
    assert_eq!(stopped, json!({"stopped": [], "withdrawn_messages": 0}));
    wait_for(&ext_live, |p| !p.has_pending_approval()).await;
    assert_no_access_notice(&ext_live, 0).await;
    env.server.force_close(&ext_id).await;

    let prov = InMemoryProvider::new(vec![]);
    let (tid, live) = env
        .open_native_bot_with(bot, prov.clone(), "yolo", true)
        .await;
    let (mcp, _l) = lease_mcp(&env.server, &tid.0, &bot.path);
    let (entered, release) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    prov.push(NativeAction::WaitAndText(entered.clone(), release, "never"));
    prov.push(NativeAction::Text("after-interrupt"));
    submit_follow_up(&env.server, &tid, "busy").await;
    entered.notified().await;
    let a2 = json!({"project": "ProjA", "prompt": "keep-on-send-int", "runtime": "agy", "worktree": false});
    assert_eq!(
        mcp.ok("session_start", a2).await.1["status"],
        json!("waiting_for_user")
    );
    let (peer_id, _) = open_live_with_mode(&env.server, None, bot.path.clone(), "yolo").await;
    let (peer_mcp, _lp) = lease_mcp(&env.server, &peer_id.0, &bot.path);
    let _ = peer_mcp
        .ok(
            "session_send",
            json!({"session_id": &tid.0, "message": "pivot", "interrupt": true}),
        )
        .await;
    wait_for(&live, |p| p.core().completed_turns().len() >= 2).await;
    assert_eq!(
        access_cards(&live).len(),
        1,
        "session_send interrupt must leave cards alone"
    );
    env.server.force_close(&peer_id).await;
    env.server.force_close(&tid).await;
}

async fn assert_withdraw_close_and_delete(env: &AccessEnv, bot: &BotRecord) {
    let (tid1, live1, _) = env.open_chui_bot(bot, "yolo", false).await;
    let cid1 = env.hold(&live1);
    let (m1, _l1) = lease_mcp(&env.server, &tid1.0, &bot.path);
    let a = json!({"project": "ProjA", "prompt": "close-me", "runtime": "agy", "worktree": false});
    assert_eq!(
        m1.ok("session_start", a.clone()).await.1["status"],
        json!("waiting_for_user")
    );
    env.server.close_for_client(cid1, 1, &tid1, false).await;
    assert!(!env.server.orchestration.access.has_pending(&tid1));
    assert!(!lock(&live1.projection).has_pending_approval());

    let (tid2, live2, _) = env.open_chui_bot(bot, "yolo", true).await;
    let (m2, _l2) = lease_mcp(&env.server, &tid2.0, &bot.path);
    assert_eq!(
        m2.ok("session_start", a).await.1["status"],
        json!("waiting_for_user")
    );
    let trash_arg = json!({"path": live2.path.display().to_string()});
    let _ = env.server.trash(trash_arg).await.unwrap();
    assert!(!env.server.orchestration.access.has_pending(&tid2));
    assert!(!lock(&live2.projection).has_pending_approval());
}

async fn assert_reload_keeps_card_and_headless_waits(env: &AccessEnv, bot: &BotRecord) {
    let (rid, rlive) =
        open_live_with_mode(&env.server, Some("agy"), bot.path.clone(), "auto").await;
    let rcid = env.hold(&rlive);
    let rmcp = Mcp::from_token(
        &env.server,
        env.server.builtin_mcp.lease_token(&rid).unwrap(),
    );
    let args = json!({"project": "ProjA", "prompt": "across-reload", "runtime": "codex", "worktree": false});
    assert_eq!(
        rmcp.ok("session_start", args).await.1["status"],
        json!("waiting_for_user")
    );
    let aid = access_cards(&rlive)[0].0.clone();

    let req = ClientRequest {
        client_id: rcid,
        seq: 1,
    };
    let reloaded = env.server.reload_for(&rid, Some(req)).await.unwrap();
    assert_eq!(access_cards(&reloaded).len(), 1);
    assert_eq!(access_cards(&reloaded)[0].0, aid);

    let (ready_tx, _) = watch::channel(None);
    let (core, _) = reloaded.state.resync();
    env.server.apply_resync(&rid, &reloaded, &ready_tx, core, 1);
    assert_eq!(access_cards(&reloaded).len(), 1);
    assert_eq!(access_cards(&reloaded)[0].0, aid);

    env.submit_answer(&rid, &aid, accept_decision(BotAccessScope::Once, "rules"))
        .await
        .unwrap();
    wait_until(
        || access_notices(&reloaded).len() == 1,
        "notice after reload",
    )
    .await;
    wait_until(
        || live_started(&reloaded).len() == 1,
        "started after reload",
    )
    .await;
    env.server.force_close(&rid).await;

    let (hid, hlive) =
        open_live_with_mode(&env.server, Some("agy"), bot.path.clone(), "auto").await;
    let hpath = hlive.path.clone();
    let hmcp = Mcp::from_token(
        &env.server,
        env.server.builtin_mcp.lease_token(&hid).unwrap(),
    );
    let h_args = json!({"project": "ProjA", "prompt": "headless-card", "runtime": "codex", "worktree": false});
    assert_eq!(
        hmcp.ok("session_start", h_args).await.1["status"],
        json!("waiting_for_user")
    );
    let haid = access_cards(&hlive)[0].0.clone();
    env.server.arm_headless_idle_close(&hid, &hlive);
    tokio::time::sleep(Duration::from_millis(120)).await;
    assert!(
        env.server.live(&hid).is_ok(),
        "headless session must stay open while card waits"
    );
    assert_eq!(lock(&hlive.projection).state(), LiveState::Waiting);

    env.submit_answer(&hid, &haid, accept_decision(BotAccessScope::Once, "rules"))
        .await
        .unwrap();
    wait_until(
        || {
            env.server.live(&hid).is_err()
                && SessionStore::open_read_only(&hpath, &CancellationToken::new())
                    .ok()
                    .is_some_and(|s| access_notices_in(&tiechui_runtime::turns(&s)).len() == 1)
        },
        "headless session finishes execution, notice, and auto-closes",
    )
    .await;
    let store = SessionStore::open_read_only(&hpath, &CancellationToken::new()).unwrap();
    assert_eq!(started_in_turns(&tiechui_runtime::turns(&store)).len(), 1);
}

#[tokio::test]
async fn bot_access_withdraw_stale_emit_leaves_no_ghost_card() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    let proj = dir.path().join("proj");
    fs::create_dir_all(&proj).unwrap();
    write_test_home(&home, Some("auto"));
    let server = Server::new(home.clone());
    let bot = create_bot(&server, "GhostBot");
    let (tid, live) = open_live_with_mode(&server, None, bot.path.clone(), "auto").await;

    let spec = super::BotAccessSpec {
        bots: vec![BotAccessBot {
            id: bot.id.clone(),
            name: bot.name.clone(),
        }],
        project: KnownProject {
            name: "ProjA".into(),
            raw_path: proj.display().to_string(),
            path: proj.clone(),
            key: proj,
            current: false,
        },
        caller: SessionCaller {
            session_id: tid.0.clone(),
            cwd: bot.path.clone(),
            kind: CallerKind::Bot { bot_id: bot.id },
        },
        subject: "race".into(),
        modes: vec!["rules".into(), "auto".into()],
        action: super::PendingAccessAction::Start(crate::session_tools::SessionStartParams {
            prompt: "race".into(),
            project: Some("ProjA".into()),
            title: None,
            worktree: Some(false),
            base_branch: None,
            runtime: None,
            model: None,
            thinking: None,
            runtime_options: None,
        }),
    };
    let aid = ApprovalId("bot-access-race-1".into());
    let req = spec.to_request();
    lock(&server.orchestration.access.cards)
        .entry(tid.clone())
        .or_default()
        .push(super::PendingAccessCard {
            approval_id: aid.clone(),
            thread_id: tid.clone(),
            spec,
        });

    server
        .orchestration
        .access
        .withdraw_session(&server, &tid, Some(&live.projection));
    server
        .orchestration
        .access
        .emit_card(&server, &tid, &live.projection, aid, req);

    assert!(
        !lock(&live.projection).has_pending_approval(),
        "stale emit after withdraw_session must not leave a ghost approval in the projection"
    );
    assert!(access_cards(&live).is_empty());
    server.shutdown_all().await;
}

pub(super) async fn seed_closed_session(
    home: &Path,
    cwd: &Path,
    mode: &str,
    title: Option<&str>,
    origin: Option<(&str, Option<&str>)>,
) -> (String, PathBuf) {
    let (sid, path, _) = seed(home, cwd, origin, "initial prompt", "initial reply");
    let cancel = CancellationToken::new();
    let mut store = SessionStore::open(&path, &cancel).unwrap();
    store
        .append(
            tiechui_session::permission_mode_entry(mode).unwrap(),
            &cancel,
        )
        .unwrap();
    store
        .append(
            tiechui_session::runtime_switch_entry("chui", "agy"),
            &cancel,
        )
        .unwrap();
    if let Some(title) = title {
        tiechui_session::update_meta(&path, |m| m.title = Some(title.to_owned())).unwrap();
    }
    (sid, path)
}

async fn raise_closed_session_mode(server: &Arc<Server>, path: &Path, mode: &str) {
    let live = server
        .open_existing_headless(path.to_path_buf())
        .await
        .unwrap();
    let tid = live.thread_id.clone();
    server
        .submit(
            &tid,
            Op::RunCommand {
                name: "permissions".into(),
                arguments: mode.into(),
            },
        )
        .await
        .unwrap();
    wait_for(&live, |p| {
        p.extension_data(PERMISSION_MODE_EVENT)
            .and_then(Value::as_str)
            == Some(mode)
    })
    .await;
    server.force_close(&tid).await;
}

#[tokio::test]
async fn bot_access_once_persists_across_restart_and_scopes_to_session_and_mode() {
    let env = AccessEnv::new("auto");
    let bot = create_bot(&env.server, "OnceBot");
    let (caller_id, caller_live, _) = env.open_chui_bot(&bot, "yolo", true).await;
    let (mcp, _l) = lease_mcp(&env.server, &caller_id.0, &bot.path);

    let start_args =
        json!({"project": "ProjA", "prompt": "once task", "runtime": "agy", "worktree": false});
    assert_eq!(
        mcp.ok("session_start", start_args).await.1["status"],
        json!("waiting_for_user")
    );
    let aid = access_cards(&caller_live)[0].0.clone();
    env.submit_answer(
        &caller_id,
        &aid,
        accept_decision(BotAccessScope::Once, "rules"),
    )
    .await
    .unwrap();
    wait_until(|| live_started(&caller_live).len() == 1, "once worker").await;
    let s1 = live_started(&caller_live)[0].session_id.clone();
    let s1_path = find_session_file_sync(&env.home, &s1.0, &CancellationToken::new()).unwrap();
    wait_until(|| env.server.live(&s1).is_err(), "s1 auto-closes").await;

    let sent1 = mcp
        .ok(
            "session_send",
            json!({"session_id": &s1.0, "message": "follow up before restart"}),
        )
        .await
        .1;
    assert_eq!(sent1["delivered"], json!("sent"), "{sent1}");
    assert!(access_cards(&caller_live).is_empty());
    wait_until(|| env.server.live(&s1).is_err(), "s1 closes again").await;

    env.server.shutdown_all().await;

    let server2 = server_with_bin(&env.home, &env.bin);
    let (caller2, live2) = open_live_with_mode(&server2, None, bot.path.clone(), "yolo").await;
    let (cid, _, _) = server2.add_client();
    server2.attach_holder(&live2, cid);
    let (mcp2, _l2) = lease_mcp(&server2, &caller2.0, &bot.path);

    let sent2 = mcp2
        .ok(
            "session_send",
            json!({"session_id": &s1.0, "message": "follow up after restart"}),
        )
        .await
        .1;
    assert_eq!(sent2["delivered"], json!("sent"), "{sent2}");
    assert!(access_cards(&live2).is_empty());
    wait_until(|| server2.live(&s1).is_err(), "s1 closes post-restart").await;

    let (s2, _) =
        seed_closed_session(&env.home, &env.proj, "rules", Some("Other Sess"), None).await;
    let s2_res = mcp2
        .ok(
            "session_send",
            json!({"session_id": &s2, "message": "other session needs card"}),
        )
        .await
        .1;
    assert_eq!(s2_res["status"], json!("waiting_for_user"), "{s2_res}");
    assert_eq!(access_cards(&live2).len(), 1);
    let c2_id = access_cards(&live2)[0].0.clone();
    server2
        .submit(
            &caller2,
            Op::ApprovalResponse {
                approval_id: c2_id,
                turn_id: None,
                decision: ApprovalDecision::Cancel,
            },
        )
        .await
        .unwrap();
    wait_for(&live2, |p| !p.has_pending_approval()).await;

    raise_closed_session_mode(&server2, &s1_path, "auto").await;
    let raised = mcp2
        .ok(
            "session_send",
            json!({"session_id": &s1.0, "message": "after user raised mode"}),
        )
        .await
        .1;
    assert_eq!(raised["status"], json!("waiting_for_user"), "{raised}");
    let cards = access_cards(&live2);
    assert_eq!(cards.len(), 1);
    assert_eq!(
        cards[0].1,
        ApprovalRequest::BotAccess {
            bots: vec![BotAccessBot {
                id: bot.id.clone(),
                name: bot.name.clone(),
            }],
            action: BotAccessAction::Send,
            project: "ProjA".into(),
            project_path: env.proj.display().to_string(),
            subject: "after user raised mode".into(),
            modes: vec!["auto".into()],
        }
    );
    server2.shutdown_all().await;
}

enum ControlExpect {
    Allow,
    Card {
        project: &'static str,
        project_path: PathBuf,
        mode: &'static str,
    },
    Refuse(&'static str),
}

async fn assert_control_case(
    server: &Server,
    caller_live: &Live,
    mcp: &Mcp<'_>,
    bot: Option<&BotRecord>,
    target_id: &str,
    target_title: &str,
    expect: &ControlExpect,
) {
    for is_send in [true, false] {
        let (tool, args, action, subject) = if is_send {
            (
                "session_send",
                json!({"session_id": target_id, "message": "table msg"}),
                BotAccessAction::Send,
                "table msg",
            )
        } else {
            (
                "session_switch_runtime",
                json!({"session_id": target_id, "runtime": "agy"}),
                BotAccessAction::SwitchRuntime,
                target_title,
            )
        };
        match expect {
            ControlExpect::Allow => {
                let res = mcp.ok(tool, args).await.1;
                assert!(res.get("status").is_none(), "{tool} {target_id}: {res}");
                assert!(access_cards(caller_live).is_empty(), "{tool} {target_id}");
                let target_tid = ThreadId(target_id.to_owned());
                wait_until(
                    || {
                        server
                            .live(&target_tid)
                            .ok()
                            .is_none_or(|live| lock(&live.projection).state() == LiveState::Idle)
                    },
                    "allowed target idle or closed",
                )
                .await;
            }
            ControlExpect::Card {
                project,
                project_path,
                mode,
            } => {
                let res = mcp.ok(tool, args).await.1;
                assert_eq!(
                    res["status"],
                    json!("waiting_for_user"),
                    "{tool} {target_id}: {res}"
                );
                let cards = access_cards(caller_live);
                assert_eq!(cards.len(), 1, "{tool} {target_id}");
                let bot = bot.unwrap();
                assert_eq!(
                    cards[0].1,
                    ApprovalRequest::BotAccess {
                        bots: vec![BotAccessBot {
                            id: bot.id.clone(),
                            name: bot.name.clone(),
                        }],
                        action,
                        project: (*project).into(),
                        project_path: project_path.display().to_string(),
                        subject: subject.into(),
                        modes: vec![(*mode).into()],
                    },
                    "{tool} {target_id}"
                );
                server
                    .orchestration
                    .withdraw_access(&caller_live.thread_id, None);
                wait_for(caller_live, |p| !p.has_pending_approval()).await;
            }
            ControlExpect::Refuse(needle) => {
                let err = mcp.err(tool, args).await;
                assert!(err.contains(needle), "{tool} {target_id}: {err}");
                assert!(access_cards(caller_live).is_empty(), "{tool} {target_id}");
            }
        }
    }
}

#[tokio::test]
async fn bot_access_control_caller_target_table() {
    let env = AccessEnv::new("auto");
    let bot1 = create_bot(&env.server, "TableBot1");
    let bot2 = create_bot(&env.server, "TableBot2");
    grant_bot_project(&env.home, &bot1.id, &env.proj, "auto");

    let wt =
        tiechui_workspace::create_worktree_with_env(&env.home, &env.proj, None, &BTreeMap::new())
            .unwrap();
    let wt_path = PathBuf::from(&wt.path);
    let unopened = env.root.join("unopened-dir");
    fs::create_dir_all(&unopened).unwrap();

    let (b1_id, b1_live) = open_live_with_mode(&env.server, None, bot1.path.clone(), "yolo").await;
    let (b2_id, b2_live) = open_live_with_mode(&env.server, None, bot2.path.clone(), "yolo").await;
    let (b1_rules, b1_rules_live) =
        open_live_with_mode(&env.server, None, bot1.path.clone(), "rules").await;
    let (ord_id, ord_live) = open_live_with_mode(&env.server, None, env.proj.clone(), "yolo").await;
    for live in [&b1_live, &b2_live, &b1_rules_live, &ord_live] {
        env.hold(live);
    }
    let ((m1, _l1), (m2, _l2), (m1_r, _l1r), (m_ord, _lo)) = (
        lease_mcp(&env.server, &b1_id.0, &bot1.path),
        lease_mcp(&env.server, &b2_id.0, &bot2.path),
        lease_mcp(&env.server, &b1_rules.0, &bot1.path),
        lease_mcp(&env.server, &ord_id.0, &env.proj),
    );

    let (own_t, _) =
        seed_closed_session(&env.home, &bot1.path, "rules", Some("Own Home"), None).await;
    let (other_t, _) =
        seed_closed_session(&env.home, &bot2.path, "rules", Some("Other Bot"), None).await;
    let (other_arch, other_arch_p) =
        seed_closed_session(&env.home, &bot2.path, "rules", Some("Other Arch"), None).await;
    tiechui_session::update_meta(&other_arch_p, |m| m.archived_at = Some(1)).unwrap();
    let (handoff_t, _) = seed_closed_session(
        &env.home,
        &bot2.path,
        "rules",
        Some("Handoff Child"),
        Some((&b1_id.0, Some(&bot1.id))),
    )
    .await;
    let (proj_rules, _) =
        seed_closed_session(&env.home, &env.proj, "rules", Some("Proj Rules"), None).await;
    let (proj_auto, _) =
        seed_closed_session(&env.home, &env.proj, "auto", Some("Proj Auto"), None).await;
    let (proj_yolo, _) =
        seed_closed_session(&env.home, &env.proj, "yolo", Some("Proj Yolo"), None).await;
    let (plain_t, _) =
        seed_closed_session(&env.home, &env.plain, "rules", Some("Plain Sess"), None).await;
    let (wt_t, _) = seed_closed_session(&env.home, &wt_path, "rules", Some("WT Sess"), None).await;
    let (unop_t, _) =
        seed_closed_session(&env.home, &unopened, "rules", Some("Dir Sess"), None).await;
    let (sess_only, _) =
        seed_closed_session(&env.home, &env.plain, "auto", Some("Sess Only"), None).await;
    tiechui_workspace::set_bot_session_grant(&env.home, &bot1.id, &sess_only, Some("auto"))
        .unwrap();
    let (arch_t, arch_p) =
        seed_closed_session(&env.home, &env.plain, "rules", Some("Arch"), None).await;
    tiechui_session::update_meta(&arch_p, |m| m.archived_at = Some(1)).unwrap();
    let (ord_disp, _) = seed_closed_session(
        &env.home,
        &env.plain,
        "rules",
        Some("Ord Disp"),
        Some((&ord_id.0, None)),
    )
    .await;

    let bot1_cases = [
        (&own_t, "Own Home", ControlExpect::Allow),
        (
            &other_t,
            "Other Bot",
            ControlExpect::Refuse("handoff_to_bot"),
        ),
        (
            &other_arch,
            "Other Arch",
            ControlExpect::Refuse("handoff_to_bot"),
        ),
        (&handoff_t, "Handoff Child", ControlExpect::Allow),
        (&proj_rules, "Proj Rules", ControlExpect::Allow),
        (&proj_auto, "Proj Auto", ControlExpect::Allow),
        (
            &proj_yolo,
            "Proj Yolo",
            ControlExpect::Card {
                project: "ProjA",
                project_path: env.proj.clone(),
                mode: "yolo",
            },
        ),
        (
            &plain_t,
            "Plain Sess",
            ControlExpect::Card {
                project: "Plain",
                project_path: env.plain.clone(),
                mode: "rules",
            },
        ),
        (&sess_only, "Sess Only", ControlExpect::Allow),
        (&arch_t, "Arch", ControlExpect::Refuse("archived")),
        (
            &unop_t,
            "Dir Sess",
            ControlExpect::Card {
                project: "unopened-dir",
                project_path: unopened.clone(),
                mode: "rules",
            },
        ),
    ];
    for (tid, title, expect) in &bot1_cases {
        assert_control_case(&env.server, &b1_live, &m1, Some(&bot1), tid, title, expect).await;
    }

    assert_control_case(
        &env.server,
        &b2_live,
        &m2,
        Some(&bot2),
        &wt_t,
        "WT Sess",
        &ControlExpect::Card {
            project: "ProjA",
            project_path: env.proj.clone(),
            mode: "rules",
        },
    )
    .await;

    for tool in ["session_send", "session_switch_runtime"] {
        let args = if tool == "session_send" {
            json!({"session_id": &proj_auto, "message": "too high"})
        } else {
            json!({"session_id": &proj_auto, "runtime": "agy"})
        };
        assert_refused_naming_both(&m1_r.err(tool, args).await, "rules", "auto");
        assert!(access_cards(&b1_rules_live).is_empty());
    }

    assert_control_case(
        &env.server,
        &ord_live,
        &m_ord,
        None,
        &ord_disp,
        "Ord Disp",
        &ControlExpect::Allow,
    )
    .await;
    assert_control_case(
        &env.server,
        &ord_live,
        &m_ord,
        None,
        &plain_t,
        "Plain Sess",
        &ControlExpect::Refuse("not dispatched"),
    )
    .await;

    for target in [&plain_t, &other_t] {
        let _ = m2.ok("session_read", json!({"session_id": target})).await;
        let _ = m2.ok("session_stop", json!({"session_id": target})).await;
        assert!(access_cards(&b2_live).is_empty());
    }
    let _ = m2.ok("session_list", json!({})).await;

    assert_switch_busy_and_dispatch_limit(&env, &bot2, &b2_id, &b2_live, &m2).await;
    assert_corrupt_control_grants(
        &env,
        &b2_live,
        &m2,
        &m1,
        &m_ord,
        (&plain_t, &own_t, &ord_disp),
    )
    .await;
    env.server.shutdown_all().await;
}

pub(super) async fn spawn_held_workers(
    env: &AccessEnv,
    cwd: &Path,
    origin: SessionOrigin,
    count: usize,
) -> (Vec<Arc<Notify>>, Vec<ThreadId>) {
    let mut releases = Vec::with_capacity(count);
    let mut active_ids = Vec::with_capacity(count);
    for _ in 0..count {
        let (in_n, rel) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
        let p = InMemoryProvider::new(vec![NativeAction::WaitAndText(
            in_n.clone(),
            rel.clone(),
            "ok",
        )]);
        let (tid, live) = attach_in_memory_native_with(
            &env.server,
            &env.home,
            cwd,
            p,
            Some(origin.clone()),
            None,
            |_, _| None,
        )
        .await;
        env.hold(&live);
        submit_follow_up(&env.server, &tid, "hold").await;
        in_n.notified().await;
        releases.push(rel);
        active_ids.push(tid);
    }
    (releases, active_ids)
}

async fn assert_switch_busy_and_dispatch_limit(
    env: &AccessEnv,
    bot2: &BotRecord,
    b2_id: &ThreadId,
    b2_live: &Live,
    m2: &Mcp<'_>,
) {
    let (entered, release) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    let busy_prov = InMemoryProvider::new(vec![NativeAction::WaitAndText(
        entered.clone(),
        release.clone(),
        "done",
    )]);
    let (busy_id, busy_live) = attach_in_memory_native_with(
        &env.server,
        &env.home,
        &env.plain,
        busy_prov,
        None,
        None,
        |_, _| None,
    )
    .await;
    env.hold(&busy_live);
    submit_follow_up(&env.server, &busy_id, "run").await;
    entered.notified().await;
    let err_run = m2
        .err(
            "session_switch_runtime",
            json!({"session_id": &busy_id.0, "runtime": "agy"}),
        )
        .await;
    assert!(err_run.contains("回合运行中"), "{err_run}");
    assert!(access_cards(b2_live).is_empty());
    release.notify_one();
    wait_for(&busy_live, |p| p.state() == LiveState::Idle).await;

    env.server.emit_synthetic_event(
        &busy_id,
        EventKind::ApprovalRequested {
            turn_id: None,
            approval_id: ApprovalId("wait-1".into()),
            request: ApprovalRequest::Permission {
                actor: None,
                call_id: "c-wait".into(),
                tool: "bash".into(),
                arguments: json!({"command": "echo hi"}),
                surface: "bash".into(),
                values: vec!["echo hi".into()],
                matched_pattern: None,
                origin: "default".into(),
                session_patterns: vec![],
                preview: None,
                reason: None,
            },
        },
    );
    wait_for(&busy_live, |p| p.has_pending_approval()).await;
    let err_wait = m2
        .err(
            "session_switch_runtime",
            json!({"session_id": &busy_id.0, "runtime": "agy"}),
        )
        .await;
    assert!(err_wait.contains("存在待决审批"), "{err_wait}");
    assert!(access_cards(b2_live).is_empty());
    env.server.force_close(&busy_id).await;

    let orig = SessionOrigin {
        session_id: b2_id.0.clone(),
        bot_id: Some(bot2.id.clone()),
    };
    let (releases, active_ids) = spawn_held_workers(env, &env.plain, orig, 8).await;
    let (ninth, _) = seed_closed_session(
        &env.home,
        &env.plain,
        "rules",
        Some("9th"),
        Some((&b2_id.0, Some(&bot2.id))),
    )
    .await;
    let lim_err = m2
        .err(
            "session_send",
            json!({"session_id": &ninth, "message": "over limit"}),
        )
        .await;
    assert!(lim_err.contains('8'), "{lim_err}");
    assert!(access_cards(b2_live).is_empty());
    for rel in releases {
        rel.notify_one();
    }
    for tid in active_ids {
        env.server.force_close(&tid).await;
    }
}

async fn assert_corrupt_control_grants(
    env: &AccessEnv,
    b2_live: &Live,
    m2: &Mcp<'_>,
    m1: &Mcp<'_>,
    m_ord: &Mcp<'_>,
    (plain_t, own_t, ord_disp): (&str, &str, &str),
) {
    let grants_path = tiechui_workspace::bot_grants_file_path(&env.home).unwrap();
    let saved = fs::read(&grants_path).unwrap();
    fs::write(&grants_path, b"{broken").unwrap();
    let err_corrupt = m2
        .err(
            "session_send",
            json!({"session_id": plain_t, "message": "corrupt"}),
        )
        .await;
    assert!(err_corrupt.contains("grants.json"), "{err_corrupt}");
    assert!(access_cards(b2_live).is_empty());
    assert_eq!(
        m1.ok(
            "session_send",
            json!({"session_id": own_t, "message": "own ok"})
        )
        .await
        .1["delivered"],
        json!("sent")
    );
    assert_eq!(
        m_ord
            .ok(
                "session_send",
                json!({"session_id": ord_disp, "message": "ord ok"})
            )
            .await
            .1["delivered"],
        json!("sent")
    );
    fs::write(&grants_path, saved).unwrap();
}

async fn run_control_answer_flows(caller_rt: &str) {
    let env = AccessEnv::new("auto");
    let bot = create_bot(&env.server, &format!("AnsBot-{caller_rt}"));
    let caller = open_bot_caller(&env, &bot, caller_rt, "yolo").await;

    let (t_send, t_send_path) =
        seed_closed_session(&env.home, &env.proj, "rules", Some("Send Target"), None).await;
    let (t_other, _) =
        seed_closed_session(&env.home, &env.proj, "rules", Some("Other Target"), None).await;
    let (t_sw, _) =
        seed_closed_session(&env.home, &env.plain, "rules", Some("Switch Target"), None).await;

    let r1 = caller
        .call(
            "session_send",
            json!({"session_id": &t_send, "message": "refused msg"}),
        )
        .await;
    assert_eq!(r1["status"], json!("waiting_for_user"));
    let aid1 = access_cards(caller.live())[0].0.clone();
    assert_eq!(
        env.submit_answer(
            caller.tid(),
            &aid1,
            accept_decision(BotAccessScope::Once, "auto")
        )
        .await
        .unwrap_err()
        .code,
        -32602
    );
    env.submit_answer(
        caller.tid(),
        &aid1,
        ApprovalDecision::Deny {
            reason: Some("nope".into()),
        },
    )
    .await
    .unwrap();
    wait_until(|| access_notices(caller.live()).len() == 1, "send refuse").await;
    assert_eq!(
        access_notices(caller.live())[0].outcome,
        NotificationOutcome::Stopped
    );
    assert_eq!(access_notices(caller.live())[0].summary, "nope");

    let _ = caller
        .call(
            "session_send",
            json!({"session_id": &t_send, "message": "msg-one"}),
        )
        .await;
    let _ = caller
        .call(
            "session_send",
            json!({"session_id": &t_send, "message": "msg-one"}),
        )
        .await;
    let _ = caller
        .call(
            "session_send",
            json!({"session_id": &t_send, "message": "msg-two"}),
        )
        .await;
    let _ = caller
        .call(
            "session_send",
            json!({"session_id": &t_other, "message": "other-session"}),
        )
        .await;
    let cards = access_cards(caller.live());
    assert_eq!(
        cards.len(),
        3,
        "duplicate msg-one joins; msg-two and t_other stay separate"
    );
    let first_aid = cards[0].0.clone();
    env.submit_answer(
        caller.tid(),
        &first_aid,
        accept_decision(BotAccessScope::Once, "rules"),
    )
    .await
    .unwrap();
    wait_until(
        || access_notices(caller.live()).len() == 3,
        "both msgs notices",
    )
    .await;
    assert_eq!(
        access_cards(caller.live()).len(),
        1,
        "t_other stays waiting"
    );
    wait_until(
        || env.server.live(&ThreadId(t_send.clone())).is_err(),
        "t_send auto-closes",
    )
    .await;
    let read_send = caller
        .call("session_read", json!({"session_id": &t_send}))
        .await;
    let dump = read_send.to_string();
    assert!(
        dump.contains("msg-one") && dump.contains("msg-two") && !dump.contains("refused msg"),
        "{dump}"
    );
    assert_eq!(
        tiechui_workspace::bot_session_grant(&env.home, &bot.id, &t_send).unwrap(),
        Some("rules".into())
    );
    if let BotCaller::Native(_, _, _, prov) = &caller {
        let prompts = lock(&prov.prompts).join("\n");
        assert!(
            prompts.contains("tool: session_send") && prompts.contains("\"delivered\":"),
            "{prompts}"
        );
    }

    let other_aid = access_cards(caller.live())[0].0.clone();
    env.submit_answer(
        caller.tid(),
        &other_aid,
        accept_decision(BotAccessScope::Project, "rules"),
    )
    .await
    .unwrap();
    wait_until(|| access_notices(caller.live()).len() == 4, "project send").await;
    assert_eq!(
        tiechui_workspace::bot_project_grant(&env.home, &bot.id, &env.proj).unwrap(),
        Some("rules".into())
    );

    let sw_refuse = caller
        .call(
            "session_switch_runtime",
            json!({"session_id": &t_sw, "runtime": "chui"}),
        )
        .await;
    assert_eq!(sw_refuse["status"], json!("waiting_for_user"));
    let sw_aid1 = access_cards(caller.live())[0].0.clone();
    env.submit_answer(caller.tid(), &sw_aid1, ApprovalDecision::Decline)
        .await
        .unwrap();
    wait_until(|| access_notices(caller.live()).len() == 5, "switch refuse").await;
    assert_eq!(
        access_notices(caller.live())[4].outcome,
        NotificationOutcome::Stopped
    );

    let _ = caller
        .call(
            "session_switch_runtime",
            json!({"session_id": &t_sw, "runtime": "chui"}),
        )
        .await;
    let sw_aid2 = access_cards(caller.live())[0].0.clone();
    env.submit_answer(
        caller.tid(),
        &sw_aid2,
        accept_decision(BotAccessScope::Once, "rules"),
    )
    .await
    .unwrap();
    wait_until(|| access_notices(caller.live()).len() == 6, "switch once").await;
    assert_eq!(
        access_notices(caller.live())[5].outcome,
        NotificationOutcome::Completed
    );
    let read_sw = caller
        .call("session_read", json!({"session_id": &t_sw}))
        .await;
    assert_eq!(read_sw["runtime"], json!("chui"), "{read_sw}");

    let (t_sw2, _) =
        seed_closed_session(&env.home, &env.plain, "rules", Some("Switch Two"), None).await;
    let _ = caller
        .call(
            "session_switch_runtime",
            json!({"session_id": &t_sw2, "runtime": "chui"}),
        )
        .await;
    let sw_aid3 = access_cards(caller.live())[0].0.clone();
    env.submit_answer(
        caller.tid(),
        &sw_aid3,
        accept_decision(BotAccessScope::Project, "rules"),
    )
    .await
    .unwrap();
    wait_until(
        || access_notices(caller.live()).len() == 7,
        "switch project",
    )
    .await;
    assert_eq!(
        tiechui_workspace::bot_project_grant(&env.home, &bot.id, &env.plain).unwrap(),
        Some("rules".into())
    );

    tiechui_workspace::set_bot_project_grant(&env.home, &bot.id, &env.proj, None).unwrap();
    tiechui_workspace::set_bot_session_grant(&env.home, &bot.id, &t_send, None).unwrap();
    let _ = caller
        .call(
            "session_send",
            json!({"session_id": &t_send, "message": "stale mode msg"}),
        )
        .await;
    let stale_aid = access_cards(caller.live())[0].0.clone();
    raise_closed_session_mode(&env.server, &t_send_path, "auto").await;
    env.submit_answer(
        caller.tid(),
        &stale_aid,
        accept_decision(BotAccessScope::Once, "rules"),
    )
    .await
    .unwrap();
    wait_until(
        || access_notices(caller.live()).len() == 8,
        "raised mode fails without second card",
    )
    .await;
    assert_eq!(
        access_notices(caller.live())[7].outcome,
        NotificationOutcome::Failed
    );
    assert!(access_cards(caller.live()).is_empty());

    env.server.shutdown_all().await;
}

#[tokio::test]
async fn bot_access_control_answers_chui() {
    run_control_answer_flows("chui").await;
}

#[tokio::test]
async fn bot_access_control_answers_codex() {
    run_control_answer_flows("codex").await;
}

struct WakeupGrantProbe {
    home: PathBuf,
    bot_id: String,
    session_ids: Vec<String>,
    observed: Mutex<Option<Vec<Option<String>>>>,
}

#[async_trait]
impl ModelProvider for WakeupGrantProbe {
    fn capabilities(&self, _: &ModelId) -> ModelCapabilities {
        ModelCapabilities {
            context_window: 128_000,
            max_output: 4096,
            reasoning: false,
            images: false,
        }
    }

    fn models(&self) -> Vec<ModelId> {
        vec![ModelId("m1".into())]
    }

    async fn stream(
        &self,
        _: ModelRequest,
        _: CancellationToken,
    ) -> Result<BoxStream<'static, Result<StreamEvent, ProviderError>>, ProviderError> {
        let snap: Vec<Option<String>> = self
            .session_ids
            .iter()
            .map(|sid| tiechui_workspace::bot_session_grant(&self.home, &self.bot_id, sid).unwrap())
            .collect();
        *lock(&self.observed) = Some(snap);
        Ok(Box::pin(futures::stream::iter([
            Ok(StreamEvent::TextDelta {
                index: 0,
                delta: "adopted".into(),
            }),
            Ok(StreamEvent::Finish {
                reason: StopReason::EndTurn,
                usage: Usage::default(),
            }),
        ])))
    }
}

#[tokio::test]
async fn bot_access_control_adopt_and_release_grants() {
    let env = AccessEnv::new("auto");
    let bot_a = create_bot(&env.server, "AdoptBotA");
    let bot_b = create_bot(&env.server, "AdoptBotB");

    let wt =
        tiechui_workspace::create_worktree_with_env(&env.home, &env.proj, None, &BTreeMap::new())
            .unwrap();
    let wt_path = PathBuf::from(&wt.path);

    let (s_live, s_live_arc) =
        open_live_with_mode(&env.server, Some("agy"), wt_path.clone(), "auto").await;
    env.hold(&s_live_arc);
    let (s_closed, _) =
        seed_closed_session(&env.home, &wt_path, "rules", Some("Closed WT"), None).await;
    let (s_arch, s_arch_p) =
        seed_closed_session(&env.home, &wt_path, "rules", Some("Arch WT"), None).await;
    tiechui_session::update_meta(&s_arch_p, |m| m.archived_at = Some(1)).unwrap();

    for sid in [&s_live.0, &s_closed, &s_arch] {
        assert_eq!(
            tiechui_workspace::bot_session_grant(&env.home, &bot_a.id, sid).unwrap(),
            None
        );
        assert_eq!(
            tiechui_workspace::bot_session_grant(&env.home, &bot_b.id, sid).unwrap(),
            None
        );
    }

    let probe = Arc::new(WakeupGrantProbe {
        home: env.home.clone(),
        bot_id: bot_a.id.clone(),
        session_ids: vec![s_live.0.clone(), s_closed.clone(), s_arch.clone()],
        observed: Mutex::new(None),
    });
    let (main_a, main_a_live) = env
        .open_native_bot_with(&bot_a, probe.clone(), "yolo", true)
        .await;
    env.server
        .workspace
        .bots()
        .unwrap()
        .update(
            &BotUpdateParams {
                bot_id: bot_a.id.clone(),
                chat_session_id: Some(Some(main_a.clone())),
                ..Default::default()
            },
            Path::new("/usr/bin/true"),
        )
        .unwrap();

    let adopt_a = bot_worktrees::handle(
        &env.server,
        "bots/worktree_adopt",
        json!({"path": &wt.path, "bot_id": &bot_a.id, "notify": true}),
    )
    .await
    .unwrap();
    assert_eq!(adopt_a["adopted"], json!(true));
    assert_eq!(adopt_a["notified"], json!(true));
    wait_for(&main_a_live, |p| {
        !p.core().completed_turns().is_empty() && p.state() == LiveState::Idle
    })
    .await;
    assert_eq!(
        *lock(&probe.observed),
        Some(vec![Some("auto".into()), Some("rules".into()), None]),
        "session grants must exist before wake-up message is sent"
    );

    let (ma, _la) = lease_mcp(&env.server, &main_a.0, &bot_a.path);
    let (b_tid, b_live) = open_live_with_mode(&env.server, None, bot_b.path.clone(), "yolo").await;
    env.hold(&b_live);
    let (mb, _lb) = lease_mcp(&env.server, &b_tid.0, &bot_b.path);
    assert_eq!(
        ma.ok(
            "session_send",
            json!({"session_id": &s_closed, "message": "from a"})
        )
        .await
        .1["delivered"],
        json!("sent")
    );
    assert!(access_cards(&main_a_live).is_empty());

    let adopt_b = bot_worktrees::handle(
        &env.server,
        "bots/worktree_adopt",
        json!({"path": &wt.path, "bot_id": &bot_b.id, "notify": false}),
    )
    .await
    .unwrap();
    assert_eq!(adopt_b["adopted"], json!(true));
    for (bid, expect) in [
        (&bot_b.id, [Some("auto"), Some("rules"), None]),
        (&bot_a.id, [None, None, None]),
    ] {
        for (sid, want) in [&s_live.0, &s_closed, &s_arch].into_iter().zip(expect) {
            assert_eq!(
                tiechui_workspace::bot_session_grant(&env.home, bid, sid).unwrap(),
                want.map(str::to_owned)
            );
        }
    }
    assert_eq!(
        mb.ok(
            "session_send",
            json!({"session_id": &s_closed, "message": "from b"})
        )
        .await
        .1["delivered"],
        json!("sent")
    );
    assert_eq!(
        ma.ok(
            "session_send",
            json!({"session_id": &s_closed, "message": "a revoked"})
        )
        .await
        .1["status"],
        json!("waiting_for_user")
    );

    let rel = bot_worktrees::handle(
        &env.server,
        "bots/worktree_release",
        json!({"path": &wt.path}),
    )
    .await
    .unwrap();
    assert_eq!(rel["released"], json!(true));
    for sid in [&s_live.0, &s_closed] {
        assert_eq!(
            tiechui_workspace::bot_session_grant(&env.home, &bot_b.id, sid).unwrap(),
            None
        );
    }
    assert_eq!(
        mb.ok(
            "session_send",
            json!({"session_id": &s_closed, "message": "b released"})
        )
        .await
        .1["status"],
        json!("waiting_for_user")
    );

    assert_unwritable_grants_block_adopt_and_release(&env, &wt.path, &bot_a, &bot_b).await;
    env.server.shutdown_all().await;
}

async fn assert_unwritable_grants_block_adopt_and_release(
    env: &AccessEnv,
    wt_path: &str,
    bot_a: &BotRecord,
    bot_b: &BotRecord,
) {
    let grants_path = tiechui_workspace::bot_grants_file_path(&env.home).unwrap();
    let bots_dir = grants_path.parent().unwrap();
    let saved = fs::read(&grants_path).unwrap();

    fs::write(&grants_path, b"{corrupt").unwrap();
    let err = bot_worktrees::handle(
        &env.server,
        "bots/worktree_adopt",
        json!({"path": wt_path, "bot_id": &bot_a.id, "notify": false}),
    )
    .await
    .unwrap_err();
    assert_eq!(err.code, -32602, "{err:?}");
    assert_eq!(
        tiechui_workspace::session_worktree(&env.home, Path::new(wt_path))
            .unwrap()
            .owner_bot_id,
        None
    );
    fs::write(&grants_path, saved).unwrap();

    bot_worktrees::handle(
        &env.server,
        "bots/worktree_adopt",
        json!({"path": wt_path, "bot_id": &bot_a.id, "notify": false}),
    )
    .await
    .unwrap();
    fs::set_permissions(bots_dir, fs::Permissions::from_mode(0o500)).unwrap();

    let adopt_err = bot_worktrees::handle(
        &env.server,
        "bots/worktree_adopt",
        json!({"path": wt_path, "bot_id": &bot_b.id, "notify": false}),
    )
    .await;
    let release_err = bot_worktrees::handle(
        &env.server,
        "bots/worktree_release",
        json!({"path": wt_path}),
    )
    .await;
    fs::set_permissions(bots_dir, fs::Permissions::from_mode(0o700)).unwrap();

    assert!(adopt_err.is_err(), "unwritable grants must fail adopt");
    assert!(release_err.is_err(), "unwritable grants must fail release");
    assert_eq!(
        tiechui_workspace::session_worktree(&env.home, Path::new(wt_path))
            .unwrap()
            .owner_bot_id
            .as_deref(),
        Some(bot_a.id.as_str()),
        "worktree registry must stay unchanged when grants write fails"
    );
}
