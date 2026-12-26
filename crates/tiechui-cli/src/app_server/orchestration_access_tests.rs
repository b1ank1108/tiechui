#![cfg(all(unix, feature = "workspace", feature = "fake-runtime"))]

use std::collections::BTreeMap;
use std::fs;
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
use tiechui_protocol::app::{BotRecord, LiveState};
use tiechui_protocol::{
    ApprovalDecision, ApprovalId, ApprovalRequest, BotAccessAction, BotAccessAnswer, BotAccessBot,
    BotAccessScope, BotProjectEntry, EventKind, Item, KnownItem, NotificationItem,
    NotificationOutcome, NotificationSource, Op, PERMISSION_MODE_EVENT, SessionStarted, ThreadId,
    Turn,
};
use tiechui_providers::{ModelProvider, ProviderError};
use tiechui_session::SessionStore;
use tokio::sync::{Notify, watch};
use tokio_util::sync::CancellationToken;

use super::super::{
    ClientRequest, Live, Server,
    bot_sessions::{
        bot_permission_tests::{
            codex_handshake_steps, codex_turn_done, install_fake_agy, install_fake_claude_script,
            install_fake_codex_script, open_live_with_mode, write_test_home,
        },
        find_session_file_sync, fold_snapshot_events,
    },
    bot_worktrees::bot_permission_tests::inner::read_worker_mode,
    delivery::tests::{
        InMemoryProvider, NativeAction, attach_in_memory_native_with, server_with_bin,
        setup_bin_env, submit_follow_up,
    },
    lock,
    orchestration::{
        KnownProject,
        tests::{Mcp, create_bot, lease_mcp},
    },
    orchestration_control::tests::{claude_init, claude_turn},
    orchestration_notices::tests::{notices_of, wait_until},
    projection::Projection,
    wait_projection,
    worktree_tests::init_repo,
};
use crate::session_tools::{CallerKind, SessionCaller, register_native_session_tools};

async fn wait_for(live: &Live, pred: impl FnMut(&Projection) -> bool) {
    wait_projection(live, pred).await.unwrap();
}

fn sync_projects(home: &Path, items: Value) {
    let synced: Vec<BotProjectEntry> = serde_json::from_value(items).unwrap();
    tiechui_workspace::sync_bot_projects(home, &synced, &BTreeMap::new()).unwrap();
}

fn access_cards(live: &Live) -> Vec<(ApprovalId, ApprovalRequest)> {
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

fn access_notices(live: &Live) -> Vec<NotificationItem> {
    access_notices_in(lock(&live.projection).core().completed_turns())
}

fn live_started(live: &Live) -> Vec<SessionStarted> {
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

struct ToolOrAckProvider {
    pending_call: Mutex<Option<ModelToolCall>>,
    prompts: Mutex<Vec<String>>,
}

impl ToolOrAckProvider {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            pending_call: Mutex::new(None),
            prompts: Mutex::new(Vec::new()),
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

struct AccessEnv {
    _dir: tempfile::TempDir,
    home: PathBuf,
    proj: PathBuf,
    server: Arc<Server>,
}

impl AccessEnv {
    fn new(host_mode: &str) -> Self {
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
        write_agy_turns(&root, 12);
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
            home,
            proj,
            server,
        }
    }

    fn hold(&self, live: &Live) -> u64 {
        let (cid, _, _) = self.server.add_client();
        self.server.attach_holder(live, cid);
        cid
    }

    async fn open_chui_bot(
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

    async fn open_native_bot_with(
        &self,
        bot: &BotRecord,
        prov: Arc<dyn ModelProvider>,
        mode: &str,
        hold: bool,
    ) -> (ThreadId, Arc<Live>) {
        let bot_id = bot.id.clone();
        let cwd = bot.path.clone();
        let orch = self.server.orchestration.clone();
        let (tid, live) = attach_in_memory_native_with(
            &self.server,
            &self.home,
            &bot.path,
            prov,
            None,
            None,
            move |sid, reg| {
                let caller = SessionCaller {
                    session_id: sid.into(),
                    cwd,
                    kind: CallerKind::Bot { bot_id },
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

    async fn submit_answer(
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

fn accept_decision(scope: BotAccessScope, mode: &str) -> ApprovalDecision {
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
            text.contains("waiting_for_user") && text.contains("不要重试"),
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
    let _ = stopper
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
