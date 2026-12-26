#![cfg(all(unix, feature = "workspace", feature = "fake-runtime"))]

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use futures::stream::BoxStream;
use serde_json::{Value, json};
use tiechui_core::{Inbox, Interactions};
use tiechui_model::{
    ModelCapabilities, ModelId, ModelRequest, StopReason, StreamEvent, ToolCall as ModelToolCall,
    Usage,
};
use tiechui_module_api::{
    ChildRegistry, Module, PermissionMode, Registry, ToolContext, ToolError, async_trait,
};
use tiechui_module_permissions::PermissionsModule;
use tiechui_protocol::app::LiveState;
use tiechui_protocol::{
    ApprovalRequest, EventKind, InputContent, Item, KnownItem, NotificationOutcome, Op,
    PERMISSION_MODE_EVENT, ThreadId,
};
use tiechui_providers::{ErrorKind, ModelProvider, ProviderError};
use tiechui_session::SessionOrigin;
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

use super::super::{
    AttachHolder, Live, Server, SessionConfigParams,
    bot_sessions::bot_permission_tests::{
        assert_refused_naming_both, codex_handshake_steps, codex_turn_done, codex_turn_start,
        install_fake_agy, install_fake_claude_script, install_fake_codex_script,
        open_live_with_mode, write_test_home,
    },
    delivery::{
        SendPayload,
        tests::{
            InMemoryProvider, NativeAction, allow_next_approval, attach_in_memory_native_with,
            server_with_bin, setup_bin_env, submit_follow_up,
        },
    },
    lock,
    orchestration::tests::{Mcp, create_bot, grant_bot_project, lease_mcp, seed, write_ndjson},
    orchestration_notices::tests::{
        ext_subagent_turn_event, notices_of, subagents_view_event, wait_until,
    },
    projection::{Projection, active_view_subagent_ids},
    wait_projection,
};
use crate::session_tools::{CallerKind, SessionCaller, register_native_session_tools};

struct EmptyChildren;
impl ChildRegistry for EmptyChildren {
    fn build(&self, _: &ToolContext, _: &str, _: &str) -> Result<Registry, ToolError> {
        Ok(Registry::default())
    }
    fn build_default(&self, _: &ToolContext, _: &str) -> Result<Registry, ToolError> {
        Ok(Registry::default())
    }
}

struct SubagentProvider(Arc<Notify>, Arc<Notify>, Arc<InMemoryProvider>);

#[async_trait]
impl ModelProvider for SubagentProvider {
    fn capabilities(&self, m: &ModelId) -> ModelCapabilities {
        self.2.capabilities(m)
    }
    fn models(&self) -> Vec<ModelId> {
        self.2.models()
    }
    async fn stream(
        &self,
        req: ModelRequest,
        cancel: CancellationToken,
    ) -> Result<BoxStream<'static, Result<StreamEvent, ProviderError>>, ProviderError> {
        if !req
            .messages
            .first()
            .is_some_and(|m| format!("{m:?}").contains("bg-sub-work"))
        {
            return self.2.stream(req, cancel).await;
        }
        self.0.notify_one();
        tokio::select! {
            () = self.1.notified() => Ok(Box::pin(futures::stream::iter([
                Ok(StreamEvent::TextDelta { index: 0, delta: "sub done".into() }),
                Ok(StreamEvent::Finish { reason: StopReason::EndTurn, usage: Usage::default() }),
            ]))),
            () = cancel.cancelled() => Err(ProviderError::new(ErrorKind::Cancelled, "cancelled")),
        }
    }
}

struct Env {
    _dir: tempfile::TempDir,
    root: PathBuf,
    home: PathBuf,
    proj: PathBuf,
    server: Arc<Server>,
}

impl Env {
    fn new(codex: Option<&[Value]>, claude: Option<&[Value]>) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let home = root.join("home");
        let (proj, server) = if let Some(cx) = codex {
            let (proj, bin) = setup_bin_env(&root, &home);
            install_fake_codex_script(&root, &bin, cx);
            if let Some(cl) = claude {
                install_fake_claude_script(&root, &bin, cl);
            }
            install_fake_agy(&root, &bin);
            (proj, server_with_bin(&home, &bin))
        } else {
            let proj = root.join("proj");
            fs::create_dir_all(&proj).unwrap();
            write_test_home(&home, Some("rules"));
            (proj, Server::new(home.clone()))
        };
        Self {
            _dir: dir,
            root,
            home,
            proj,
            server,
        }
    }

    fn hold(&self, live: &Live) {
        let (cid, _, _) = self.server.add_client();
        self.server.attach_holder(live, cid);
    }

    fn mcp(
        &self,
        id: &ThreadId,
        cwd: &Path,
    ) -> (Mcp<'_>, Arc<super::super::builtin_mcp::BuiltinMcpLease>) {
        lease_mcp(&self.server, &id.0, cwd)
    }

    async fn open(&self, rt: Option<&str>, mode: &str, hold: bool) -> (ThreadId, Arc<Live>) {
        let (id, live) = open_live_with_mode(&self.server, rt, self.proj.clone(), mode).await;
        if hold {
            self.hold(&live);
        }
        (id, live)
    }

    async fn bot_mcp(
        &self,
        name: &str,
    ) -> (
        ThreadId,
        Arc<Live>,
        Mcp<'_>,
        Arc<super::super::builtin_mcp::BuiltinMcpLease>,
    ) {
        let bot = create_bot(&self.server, name);
        grant_bot_project(&self.home, &bot.id, &self.proj, "yolo");
        let (id, live) = open_live_with_mode(&self.server, None, bot.path.clone(), "rules").await;
        self.hold(&live);
        let (m, lease) = self.mcp(&id, &bot.path);
        (id, live, m, lease)
    }

    fn seed(&self, origin: Option<&ThreadId>, u: &str, r: &str) -> (String, PathBuf) {
        let o = origin.map(|t| (t.0.as_str(), None));
        let (id, path, _) = seed(&self.home, &self.proj, o, u, r);
        (id, path)
    }

    async fn native(
        &self,
        prov: Arc<dyn ModelProvider>,
        origin: Option<&ThreadId>,
        hold: bool,
        setup: impl FnOnce(&str, &mut Registry) -> Option<Inbox>,
    ) -> (ThreadId, Arc<Live>) {
        let (id, live) = attach_in_memory_native_with(
            &self.server,
            &self.home,
            &self.proj,
            prov,
            origin.map(orig),
            None,
            setup,
        )
        .await;
        if hold {
            self.hold(&live);
        }
        (id, live)
    }

    async fn spawn_gated(
        &self,
        parent: &ThreadId,
        held: bool,
    ) -> (ThreadId, Arc<Live>, Arc<Notify>) {
        let (in_n, rel) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
        let prov = InMemoryProvider::new(vec![
            NativeAction::WaitAndText(in_n.clone(), rel, "never"),
            NativeAction::Text("n2"),
        ]);
        let (tid, live) = self.native(prov, Some(parent), held, |_, _| None).await;
        (tid, live, in_n)
    }

    async fn spawn_bg_sub(
        &self,
        tail: Vec<NativeAction>,
    ) -> (
        ThreadId,
        Arc<Live>,
        Arc<InMemoryProvider>,
        Arc<Notify>,
        Interactions,
    ) {
        let (s_in, s_rel) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
        let (t_in, t_rel) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
        let mut acts = vec![
            NativeAction::ToolCalls(vec![tc(
                "tc-s",
                "subagent",
                json!({"task": "bg-sub-work", "background": true}),
            )]),
            NativeAction::Text("bg"),
            NativeAction::WaitAndText(t_in.clone(), t_rel, "never"),
        ];
        acts.extend(tail);
        let parent = InMemoryProvider::new(acts);
        let prov = Arc::new(SubagentProvider(
            s_in.clone(),
            s_rel.clone(),
            Arc::clone(&parent),
        ));
        let (hb, (ix, inbox)) = (self.home.clone(), Interactions::new());
        let (tid, live) = self
            .native(prov, None, true, |_, reg| {
                tiechui_module_subagents::SubagentsModule {
                    home: hb,
                    trusted: true,
                    confirmation: None,
                    children: Arc::new(EmptyChildren),
                    external_runtimes: None,
                }
                .register(reg, &Default::default())
                .unwrap();
                Some(inbox)
            })
            .await;
        submit_follow_up(&self.server, &tid, "launch").await;
        s_in.notified().await;
        wait_for(&live, |p| {
            p.state() == LiveState::Idle && active_view_subagent_ids(p.core()) == ["ag1"]
        })
        .await;
        submit_follow_up(&self.server, &tid, "main").await;
        t_in.notified().await;
        (tid, live, parent, s_rel, ix)
    }

    fn rules_tools(&self, sid: &str, reg: &mut Registry, with_perms: bool) -> Option<Inbox> {
        let inbox = with_perms.then(|| {
            let (ix, inbox) = Interactions::new();
            let perms = PermissionsModule::with_requester(
                self.proj.clone(),
                self.home.clone(),
                Arc::new(crate::approvals::Requester(ix)),
            );
            perms.mode().set(PermissionMode::Rules);
            perms.register(reg, &Default::default()).unwrap();
            inbox
        });
        let c = SessionCaller {
            session_id: sid.into(),
            cwd: self.proj.clone(),
            kind: CallerKind::Ordinary,
        };
        register_native_session_tools(reg, self.server.orchestration.clone(), c).unwrap();
        inbox
    }
}

fn orig(id: &ThreadId) -> SessionOrigin {
    SessionOrigin {
        session_id: id.0.clone(),
        bot_id: None,
    }
}
fn tc(id: &str, name: &str, arguments: Value) -> ModelToolCall {
    ModelToolCall {
        id: id.into(),
        name: name.into(),
        arguments,
        opaque: None,
    }
}
fn pj(s: &str) -> Value {
    serde_json::from_str(s).unwrap()
}
fn stopped_one(sid: &str, turn: bool, subs: &[&str]) -> Value {
    json!({"stopped": [{"session_id": sid, "turn": turn, "subagents": subs}], "withdrawn_messages": 0})
}
fn sw_args(sid: &str, rt: &str) -> Value {
    json!({"session_id": sid, "runtime": rt})
}
async fn stop(m: &Mcp<'_>, sid: &str) -> Value {
    m.ok("session_stop", json!({"session_id": sid})).await.1
}
async fn send(m: &Mcp<'_>, sid: &str, msg: &str) -> Value {
    m.ok("session_send", json!({"session_id": sid, "message": msg}))
        .await
        .1
}
async fn wait_for(live: &Live, pred: impl FnMut(&Projection) -> bool) {
    wait_projection(live, pred).await.unwrap();
}

#[tokio::test]
async fn session_stop_cascade_bot_stops_target_children_subagent_and_queues() {
    let env = Env::new(None, None);
    let (_, bot_live, bm, _l1) = env.bot_mcp("StopBot").await;
    let (_, _, om, _l2) = env.bot_mcp("OtherBot").await;

    let (t_id, t_live, t_prov, _, _ix) = env
        .spawn_bg_sub(vec![NativeAction::Text("r1"), NativeAction::Text("r2")])
        .await;
    let (tm, _lt) = env.mcp(&t_id, &env.proj);
    let (c1, c1_live, c1_in) = env.spawn_gated(&t_id, true).await;
    let (c2, c2_live, c2_in) = env.spawn_gated(&t_id, false).await;

    send(&tm, &c1.0, "c1-work").await;
    c1_in.notified().await;
    assert_eq!(
        send(&tm, &c1.0, "c1-q").await["delivered"],
        json!("steered")
    );
    send(&tm, &c2.0, "c2-work").await;
    c2_in.notified().await;
    env.server.arm_headless_idle_close(&c2, &c2_live);

    submit_follow_up(&env.server, &t_id, "user-stays").await;
    assert_eq!(
        send(&bm, &t_id.0, "bot-gone").await["delivered"],
        json!("steered")
    );
    assert_eq!(
        send(&om, &t_id.0, "other-stays").await["delivered"],
        json!("steered")
    );

    let res = stop(&bm, &t_id.0).await;
    assert_eq!(res["withdrawn_messages"], json!(2));
    assert!(res.get("still_running").is_none(), "{res}");
    let mut got: Vec<_> = res["stopped"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| {
            (
                e["session_id"].as_str().unwrap(),
                e["turn"].as_bool().unwrap(),
                e["subagents"].clone(),
            )
        })
        .collect();
    got.sort_by_key(|x| x.0);
    let mut exp = vec![
        (&*t_id.0, true, json!(["ag1"])),
        (&*c1.0, true, json!([])),
        (&*c2.0, true, json!([])),
    ];
    exp.sort_by_key(|x| x.0);
    assert_eq!(got, exp);

    wait_for(&t_live, |p| {
        p.core().completed_turns().len() >= 4 && p.state() == LiveState::Idle
    })
    .await;
    wait_until(|| env.server.live(&c2).is_err(), "unheld c2 auto-closes").await;
    assert!(active_view_subagent_ids(lock(&t_live.projection).core()).is_empty());
    assert_eq!(lock(&c1_live.projection).core().completed_turns().len(), 1);
    assert!(lock(&c1_live.projection).core().queue_state().1.is_empty());

    let prompts = t_prov.prompts();
    let tail = &prompts[prompts.len() - 2..];
    assert!(
        tail[0].contains("other-stays") && tail[1].contains("user-stays"),
        "{tail:?}"
    );
    assert!(prompts.iter().all(|p| !p.contains("bot-gone")));

    tokio::time::sleep(Duration::from_millis(650)).await;
    assert!(notices_of(lock(&t_live.projection).core().completed_turns()).is_empty());
    assert!(notices_of(lock(&bot_live.projection).core().completed_turns()).is_empty());
    env.server.shutdown_all().await;
}

#[tokio::test]
async fn session_stop_cascade_false_only_stops_turn() {
    let env = Env::new(None, None);
    let (_, _, bm, _lb) = env.bot_mcp("NoCascadeBot").await;
    let (t_id, t_live, _, sub_rel, _ix) = env.spawn_bg_sub(vec![]).await;
    let (c_id, c_live, c_in) = env.spawn_gated(&t_id, true).await;
    submit_follow_up(&env.server, &c_id, "child work").await;
    c_in.notified().await;

    let (_, res) = bm
        .ok(
            "session_stop",
            json!({"session_id": &t_id.0, "cascade": false}),
        )
        .await;
    assert_eq!(res, stopped_one(&t_id.0, true, &[]));
    assert_eq!(
        active_view_subagent_ids(lock(&t_live.projection).core()),
        ["ag1"]
    );
    assert_eq!(lock(&c_live.projection).state(), LiveState::Running);
    sub_rel.notify_one();
    env.server.shutdown_all().await;
}

fn sorted_stopped_ids(res: &Value) -> Vec<&str> {
    let mut got: Vec<&str> = res["stopped"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["session_id"].as_str().unwrap())
        .collect();
    got.sort();
    got
}

#[tokio::test]
async fn session_stop_cascade_three_levels_and_cascade_false() {
    let env = Env::new(None, None);
    let (_, _, zm, _lz) = env.bot_mcp("TopStopperBot").await;

    let (top_in1, top_rel1) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    let (top_in2, top_rel2) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    let top_prov = InMemoryProvider::new(vec![
        NativeAction::WaitAndText(top_in1.clone(), top_rel1, "never-1"),
        NativeAction::Text("top-user-1"),
        NativeAction::WaitAndText(top_in2.clone(), top_rel2, "never-2"),
        NativeAction::Text("top-user-2"),
    ]);
    let (top_id, top_live) = env.native(top_prov.clone(), None, true, |_, _| None).await;
    let (mid_id, mid_live, mid_in) = env.spawn_gated(&top_id, true).await;
    let (leaf_id, leaf_live, leaf_in) = env.spawn_gated(&mid_id, true).await;

    let (top_m, _lt) = env.mcp(&top_id, &env.proj);
    let (mid_m, _lm) = env.mcp(&mid_id, &env.proj);

    send(&zm, &top_id.0, "top-run-1").await;
    top_in1.notified().await;
    send(&top_m, &mid_id.0, "mid-run").await;
    mid_in.notified().await;
    send(&mid_m, &leaf_id.0, "leaf-run").await;
    leaf_in.notified().await;

    assert_eq!(
        send(&zm, &top_id.0, "q-from-z-1").await["delivered"],
        json!("steered")
    );
    submit_follow_up(&env.server, &top_id, "user-top-1").await;
    assert_eq!(
        send(&top_m, &mid_id.0, "q-from-top").await["delivered"],
        json!("steered")
    );
    submit_follow_up(&env.server, &mid_id, "user-mid").await;
    assert_eq!(
        send(&mid_m, &leaf_id.0, "q-from-mid").await["delivered"],
        json!("steered")
    );
    submit_follow_up(&env.server, &leaf_id, "user-leaf").await;

    let (_, res_no_cascade) = zm
        .ok(
            "session_stop",
            json!({"session_id": &top_id.0, "cascade": false}),
        )
        .await;
    assert_eq!(
        res_no_cascade,
        json!({"stopped": [{"session_id": &top_id.0, "turn": true, "subagents": []}], "withdrawn_messages": 1})
    );
    wait_for(&top_live, |p| {
        p.core().completed_turns().len() >= 2 && p.state() == LiveState::Idle
    })
    .await;
    assert_eq!(lock(&mid_live.projection).state(), LiveState::Running);
    assert_eq!(lock(&leaf_live.projection).state(), LiveState::Running);
    assert_eq!(lock(&mid_live.projection).core().queue_state().0.len(), 1);
    assert_eq!(lock(&leaf_live.projection).core().queue_state().0.len(), 1);

    send(&zm, &top_id.0, "top-run-2").await;
    top_in2.notified().await;
    assert_eq!(
        send(&zm, &top_id.0, "q-from-z-2").await["delivered"],
        json!("steered")
    );
    submit_follow_up(&env.server, &top_id, "user-top-2").await;

    let res_cascade = stop(&zm, &top_id.0).await;
    assert_eq!(res_cascade["withdrawn_messages"], json!(3));
    assert!(res_cascade.get("still_running").is_none(), "{res_cascade}");
    let mut exp = vec![top_id.0.as_str(), mid_id.0.as_str(), leaf_id.0.as_str()];
    exp.sort();
    assert_eq!(sorted_stopped_ids(&res_cascade), exp);

    wait_for(&top_live, |p| {
        p.core().completed_turns().len() >= 4 && p.state() == LiveState::Idle
    })
    .await;
    wait_for(&mid_live, |p| {
        p.core().completed_turns().len() >= 2 && p.state() == LiveState::Idle
    })
    .await;
    wait_for(&leaf_live, |p| {
        p.core().completed_turns().len() >= 2 && p.state() == LiveState::Idle
    })
    .await;
    assert!(lock(&mid_live.projection).core().queue_state().0.is_empty());
    assert!(
        lock(&leaf_live.projection)
            .core()
            .queue_state()
            .0
            .is_empty()
    );
    let top_prompts = top_prov.prompts();
    assert!(
        top_prompts.iter().any(|p| p.contains("user-top-1"))
            && top_prompts.iter().any(|p| p.contains("user-top-2"))
            && top_prompts.iter().all(|p| !p.contains("q-from-z-")),
        "{top_prompts:?}"
    );
    tokio::time::sleep(Duration::from_millis(650)).await;
    assert!(notices_of(lock(&top_live.projection).core().completed_turns()).is_empty());
    assert!(notices_of(lock(&mid_live.projection).core().completed_turns()).is_empty());

    assert_stop_cascade_closed_top_and_cards(&env, &zm).await;
    env.server.shutdown_all().await;
}

async fn assert_stop_cascade_closed_top_and_cards(env: &Env, zm: &Mcp<'_>) {
    let bot_a = create_bot(&env.server, "CardStopA");
    let bot_b = create_bot(&env.server, "CardStopB");
    let plain = env.root.join("plain-stop");
    fs::create_dir_all(&plain).unwrap();
    let synced: Vec<tiechui_protocol::BotProjectEntry> = serde_json::from_value(json!([
        {"id": "p1", "name": "Proj", "path": &env.proj},
        {"id": "p2", "name": "NoGrant", "path": &plain}
    ]))
    .unwrap();
    tiechui_workspace::sync_bot_projects(&env.home, &synced, &std::collections::BTreeMap::new())
        .unwrap();

    let (top_closed, _) = env.seed(None, "done", "ok");
    let top_tid = ThreadId(top_closed.clone());
    let mid_orig = SessionOrigin {
        session_id: top_closed.clone(),
        bot_id: Some(bot_a.id.clone()),
    };
    let (mid_in, mid_rel) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    let (mid_id, mid_live) = attach_in_memory_native_with(
        &env.server,
        &env.home,
        &bot_b.path,
        InMemoryProvider::new(vec![NativeAction::WaitAndText(
            mid_in.clone(),
            mid_rel,
            "never",
        )]),
        Some(mid_orig.clone()),
        None,
        |_, _| None,
    )
    .await;
    env.hold(&mid_live);
    let (leaf_id, leaf_live, leaf_in) = env.spawn_gated(&mid_id, true).await;

    let (mid_m, _lm) = super::super::orchestration::tests::lease_mcp_with_origin(
        &env.server,
        &mid_id.0,
        &bot_b.path,
        Some(&mid_orig),
    );
    let card_res = mid_m
        .ok(
            "session_start",
            json!({"project": "NoGrant", "prompt": "blocked", "runtime": "agy", "worktree": false}),
        )
        .await
        .1;
    assert_eq!(card_res["status"], json!("waiting_for_user"));
    assert!(env.server.orchestration.access.has_pending(&mid_id));

    submit_follow_up(&env.server, &mid_id, "mid-active").await;
    mid_in.notified().await;
    grant_bot_project(&env.home, &bot_a.id, &env.proj, "yolo");
    grant_bot_project(&env.home, &bot_b.id, &env.proj, "yolo");
    send(&mid_m, &leaf_id.0, "leaf-active").await;
    leaf_in.notified().await;
    assert_eq!(
        send(&mid_m, &leaf_id.0, "leaf-q-from-mid").await["delivered"],
        json!("steered")
    );

    let res = stop(zm, &top_tid.0).await;
    assert_eq!(res["withdrawn_messages"], json!(1));
    let mut exp = vec![mid_id.0.as_str(), leaf_id.0.as_str()];
    exp.sort();
    assert_eq!(sorted_stopped_ids(&res), exp);
    assert!(!env.server.orchestration.access.has_pending(&mid_id));
    assert!(!lock(&mid_live.projection).has_pending_approval());
    assert!(
        lock(&leaf_live.projection)
            .core()
            .queue_state()
            .0
            .is_empty()
    );
}

#[tokio::test]
async fn session_stop_cascade_idle_closed_approval_foreign_and_goal() {
    let env = Env::new(None, None);
    let (caller, _) = env.open(None, "rules", true).await;
    let (mcp, _lc) = env.mcp(&caller, &env.proj);
    let (_, _, bm, _lb) = env.bot_mcp("GoalBot").await;

    let (closed_id, _) = env.seed(Some(&caller), "hi", "done");
    let (idle_id, _) = env
        .native(
            InMemoryProvider::new(vec![]),
            Some(&caller),
            false,
            |_, _| None,
        )
        .await;
    for t in [&closed_id, &idle_id.0] {
        assert_eq!(
            stop(&mcp, t).await,
            json!({"stopped": [], "withdrawn_messages": 0})
        );
    }
    assert!(env.server.live(&ThreadId(closed_id)).is_err());

    let (f_closed, _) = env.seed(None, "other", "done");
    let (f_open, _) = env.open(None, "rules", false).await;
    for (t, needle) in [
        (&caller.0, "current session"),
        (&f_open.0, "not dispatched"),
        (&f_closed, "not dispatched"),
    ] {
        assert!(
            mcp.err("session_stop", json!({"session_id": t}))
                .await
                .contains(needle)
        );
    }
    assert!(env.server.live(&ThreadId(f_closed)).is_err());

    let act = NativeAction::ToolCalls(vec![tc("tc-a", "session_stop", json!({"session_id": "x"}))]);
    let (w_id, w_live) = env
        .native(
            InMemoryProvider::new(vec![act]),
            Some(&caller),
            true,
            |sid, reg| env.rules_tools(sid, reg, true),
        )
        .await;
    submit_follow_up(&env.server, &w_id, "need approval").await;
    wait_for(&w_live, |p| p.has_pending_approval()).await;
    assert_eq!(stop(&mcp, &w_id.0).await, stopped_one(&w_id.0, true, &[]));
    assert!(!lock(&w_live.projection).has_pending_approval());

    let (g_in, g_rel) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    let gp = InMemoryProvider::new(vec![
        NativeAction::WaitAndText(g_in.clone(), g_rel, "s1"),
        NativeAction::Text("no"),
    ]);
    let (_g_ix, g_inbox) = Interactions::new();
    let (g_id, g_live) = env
        .native(gp.clone(), None, true, |_, reg| {
            tiechui_module_goal::GoalModule
                .register(reg, &Default::default())
                .unwrap();
            Some(g_inbox)
        })
        .await;
    env.server
        .submit(
            &g_id,
            Op::RunCommand {
                name: "goal".into(),
                arguments: "finish".into(),
            },
        )
        .await
        .unwrap();
    g_in.notified().await;
    assert_eq!(stop(&bm, &g_id.0).await, stopped_one(&g_id.0, true, &[]));
    tokio::time::sleep(Duration::from_millis(250)).await;
    assert_eq!(
        lock(&g_live.projection)
            .extension_data("tiechui.goal.view")
            .and_then(|v| v["status"].as_str()),
        Some("paused")
    );
    assert_eq!(gp.prompts().len(), 1);
    env.server.shutdown_all().await;
}

pub(in crate::app_server) fn claude_init(id: &str) -> Vec<Value> {
    vec![
        pj(r#"{"expect":{"type":"control_request","request":{"subtype":"initialize"}}}"#),
        pj(&format!(
            r#"{{"emit":{{"type":"control_response","response":{{"subtype":"success","request_id":"$id","response":{{"commands":[],"models":[{{"value":"{id}","resolvedModel":"{id}","displayName":"{id}","description":"{id}","supportsEffort":true,"supportedEffortLevels":["high"],"supportsAdaptiveThinking":true,"supportsThinkingOff":false}}]}}}}}}}}"#
        )),
    ]
}

pub(in crate::app_server) fn claude_turn(mid: &str, text: Option<&str>) -> Vec<Value> {
    let mut v = vec![
        pj(r#"{"expect":{"type":"user"}}"#),
        pj(&format!(
            r#"{{"emit":{{"type":"stream_event","session_id":"fc","parent_tool_use_id":null,"api_message_id":"{mid}","event":{{"type":"message_start","message":{{"id":"{mid}","role":"assistant","content":[]}}}}}}}}"#
        )),
    ];
    if let Some(t) = text {
        v.insert(1, pj(r#"{"emit":{"type":"system","subtype":"init","model":"claude-fake","session_id":"fc","parent_tool_use_id":null}}"#));
        for ev in [
            r#"{"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}"#.into(),
            format!(r#"{{"type":"content_block_delta","index":0,"delta":{{"type":"text_delta","text":"{t}"}}}}"#),
            r#"{"type":"content_block_stop","index":0}"#.into(),
            r#"{"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"input_tokens":1,"output_tokens":1}}"#.into(),
            r#"{"type":"message_stop"}"#.into(),
        ] {
            v.push(pj(&format!(r#"{{"emit":{{"type":"stream_event","session_id":"fc","parent_tool_use_id":null,"api_message_id":"{mid}","event":{ev}}}}}"#)));
        }
        v.push(pj(&format!(r#"{{"emit":{{"type":"result","subtype":"success","is_error":false,"result":"{t}","terminal_reason":"completed","session_id":"fc","parent_tool_use_id":null}}}}"#)));
    } else {
        v.extend([
            pj(r#"{"expect":{"type":"control_request","request":{"subtype":"interrupt"}}}"#),
            pj(r#"{"emit":{"type":"control_response","response":{"subtype":"success","request_id":"$id","response":{"still_queued":[]}}}}"#),
            pj(r#"{"emit":{"type":"result","subtype":"error_during_execution","is_error":true,"result":null,"errors":["aborted"],"terminal_reason":"aborted_streaming","session_id":"fc","parent_tool_use_id":null}}"#),
        ]);
    }
    v
}

#[tokio::test]
async fn session_stop_cascade_external_background_subagent() {
    let mut cl_steps = claude_init("claude-fake");
    cl_steps.extend([
        pj(r#"{"expect":{"type":"user"}}"#),
        pj(r#"{"emit":{"type":"system","subtype":"init","model":"claude-fake","session_id":"fc","parent_tool_use_id":null}}"#),
        pj(r#"{"emit":{"type":"system","subtype":"task_started","task_id":"bg-c1","tool_use_id":"tu-1","task_type":"local_agent","is_backgrounded":true,"description":"bg","session_id":"fc","parent_tool_use_id":null}}"#),
        pj(r#"{"emit":{"type":"result","subtype":"success","is_error":false,"result":"ok","terminal_reason":"completed","session_id":"fc","parent_tool_use_id":null}}"#),
        pj(r#"{"expect":{"type":"control_request","request":{"subtype":"interrupt"}}}"#),
        pj(r#"{"emit":{"type":"control_response","response":{"subtype":"success","request_id":"$id","response":{}}}}"#),
        pj(r#"{"emit":{"type":"system","subtype":"task_notification","task_id":"bg-c1","tool_use_id":"tu-1","status":"stopped","summary":"s","session_id":"fc","parent_tool_use_id":null}}"#),
    ]);
    let env = Env::new(Some(&codex_handshake_steps("thr-bg")), Some(&cl_steps));
    let (_, _, bm, _lb) = env.bot_mcp("ExtSubBot").await;
    let (cl_id, cl_live) = env.open(Some("claude"), "rules", true).await;
    submit_follow_up(&env.server, &cl_id, "bg").await;
    wait_for(&cl_live, |p| {
        p.state() == LiveState::Idle && p.has_active_subagent()
    })
    .await;
    assert_eq!(
        stop(&bm, &cl_id.0).await,
        stopped_one(&cl_id.0, false, &["bg-c1"])
    );
    env.server.shutdown_all().await;
}

#[tokio::test]
async fn session_stop_cascade_notifies_other_requester() {
    let env = Env::new(None, None);
    let (_, bot_live, bm, _lb) = env.bot_mcp("NoticeStopBot").await;
    let (w_id, w_live) = env
        .native(
            InMemoryProvider::new(vec![NativeAction::Text("ok")]),
            None,
            true,
            |_, _| None,
        )
        .await;
    let (wm, _lw) = env.mcp(&w_id, &env.proj);
    let (x_id, _, x_in) = env.spawn_gated(&w_id, true).await;
    send(&wm, &x_id.0, "watch").await;
    x_in.notified().await;
    stop(&bm, &x_id.0).await;
    wait_for(&w_live, |p| {
        !notices_of(p.core().completed_turns()).is_empty() && p.state() == LiveState::Idle
    })
    .await;
    let n = &notices_of(lock(&w_live.projection).core().completed_turns())[0].notifications[0];
    assert_eq!(
        (&*n.task_id, n.outcome),
        (&*x_id.0, NotificationOutcome::Stopped)
    );
    assert!(notices_of(lock(&bot_live.projection).core().completed_turns()).is_empty());
    env.server.shutdown_all().await;
}

#[tokio::test]
async fn session_stop_cascade_still_running_and_sending_kept() {
    let env = Env::new(Some(&codex_handshake_steps("thr-left")), None);
    let (bot_id, _, bm, _lb) = env.bot_mcp("StillRunBot").await;
    let (cx_id, cx_live) = env.open(Some("codex"), "rules", true).await;
    env.server
        .emit_synthetic_event(&cx_id, ext_subagent_turn_event(true));
    env.server
        .emit_synthetic_event(&cx_id, subagents_view_event(&cx_id.0, "Completed", 0));
    let cid = SendPayload::for_caller(&bot_id.0, "fly".into()).client_id;
    let q_ev: EventKind = serde_json::from_value(pj(&format!(
        r#"{{"kind":"queue_updated","steering":[],"paused":false,"follow_up":[{{"message_id":"ms","submission_id":"ss","client_id":"{cid}","content":[{{"kind":"text","text":"fly"}}],"target":{{"runtime":"codex","provider":"openai","model":"gpt-fake","runtime_options":{{}}}},"state":"sending"}}]}}"#
    ))).unwrap();
    env.server.emit_synthetic_event(&cx_id, q_ev);
    wait_for(&cx_live, |p| {
        p.has_active_subagent() && !p.core().queue_state().1.is_empty()
    })
    .await;
    assert_eq!(
        stop(&bm, &cx_id.0).await,
        json!({"stopped": [], "withdrawn_messages": 0, "still_running": [{"session_id": &cx_id.0, "turn": false, "subagents": ["ext-a1"]}]})
    );
    env.server.shutdown_all().await;
}

#[tokio::test]
async fn session_stop_cascade_external_paused_queue_withdraw() {
    let env = Env::new(Some(&codex_handshake_steps("thr-q")), None);
    let (_, _, bm, _lb) = env.bot_mcp("QueueBot").await;
    let (cx_id, cx_live) = env.open(Some("codex"), "rules", true).await;
    env.server
        .submit(&cx_id, Op::SetQueuePaused { paused: true })
        .await
        .unwrap();
    wait_for(&cx_live, |p| p.core().queue_state().2).await;
    assert_eq!(
        send(&bm, &cx_id.0, "bot-queued").await["delivered"],
        json!("queued")
    );
    submit_follow_up(&env.server, &cx_id, "user-stays").await;
    wait_for(&cx_live, |p| p.core().queue_state().1.len() == 2).await;
    assert_eq!(
        stop(&bm, &cx_id.0).await,
        json!({"stopped": [], "withdrawn_messages": 1})
    );
    wait_for(&cx_live, |p| p.core().queue_state().1.len() == 1).await;
    {
        let proj = lock(&cx_live.projection);
        let (steer, follow, paused) = proj.core().queue_state();
        assert!(paused && steer.is_empty() && follow.len() == 1);
        assert_eq!(
            follow[0].content,
            [InputContent::Text {
                text: "user-stays".into()
            }]
        );
    }
    env.server.shutdown_all().await;
}

#[tokio::test]
async fn session_permission_switch_runtime_table_and_lifecycle() {
    let env = Env::new(Some(&codex_handshake_steps("thr-sw")), None);
    let bot = create_bot(&env.server, "SwitchBot");
    grant_bot_project(&env.home, &bot.id, &env.proj, "yolo");
    let modes = ["rules", "auto", "yolo"];
    for (ci, cm) in modes.iter().enumerate() {
        let (ord_id, _) = env.open(None, cm, false).await;
        let (bot_id, _) = open_live_with_mode(&env.server, None, bot.path.clone(), cm).await;
        let ((om, _lo), (bm, _lb)) = (env.mcp(&ord_id, &env.proj), env.mcp(&bot_id, &bot.path));
        for (ti, tm) in modes.iter().enumerate() {
            let cfg = SessionConfigParams {
                model: Some("alpha/m1".into()),
                mode: Some((*tm).into()),
                ..Default::default()
            };
            let (tid, tl) = env
                .server
                .start_new(
                    None,
                    env.proj.clone(),
                    cfg,
                    false,
                    Some(orig(&ord_id)),
                    AttachHolder::Headless,
                )
                .await
                .unwrap();
            wait_for(&tl, |p| {
                p.extension_data(PERMISSION_MODE_EVENT)
                    .and_then(Value::as_str)
                    == Some(*tm)
            })
            .await;
            env.server.force_close(&tid).await;
            for m in [&om, &bm] {
                let a = sw_args(&tid.0, "agy");
                if ti > ci {
                    assert_refused_naming_both(&m.err("session_switch_runtime", a).await, cm, tm);
                } else {
                    assert_eq!(
                        m.ok("session_switch_runtime", a).await.1["runtime"],
                        json!("agy")
                    );
                }
                assert!(env.server.live(&tid).is_err());
            }
        }
        env.server.force_close(&ord_id).await;
        env.server.force_close(&bot_id).await;
    }
    assert_switch_lifecycle_and_approval(&env).await;
    env.server.shutdown_all().await;
}

async fn assert_switch_lifecycle_and_approval(env: &Env) {
    let (caller, _) = env.open(None, "rules", false).await;
    let (mcp, _l) = env.mcp(&caller, &env.proj);
    let (cid, _) = env.seed(Some(&caller), "keep-u", "keep-r");
    assert_eq!(
        mcp.ok("session_switch_runtime", sw_args(&cid, "codex"))
            .await
            .1,
        json!({"session_id": &cid, "runtime": "codex", "model": "gpt-fake"})
    );
    assert!(env.server.live(&ThreadId(cid.clone())).is_err());
    let (_, r1) = mcp.read(&cid).await;
    assert_eq!(
        (
            &r1["runtime"],
            &r1["turns"][0]["user"],
            &r1["turns"][0]["reply"]
        ),
        (&json!("codex"), &json!("keep-u"), &json!("keep-r"))
    );

    write_ndjson(
        &env.root.join("codex.ndjson"),
        &codex_steps("thr-sw", true, vec![]),
    );
    assert_eq!(
        mcp.ok(
            "session_switch_runtime",
            json!({"session_id": &cid, "runtime": "chui", "runtime_options": {}})
        )
        .await
        .1,
        json!({"session_id": &cid, "runtime": "chui", "model": "alpha/m1"})
    );
    assert!(env.server.live(&ThreadId(cid.clone())).is_err());
    assert_eq!(mcp.read(&cid).await.1["turns"][0]["reply"], json!("keep-r"));

    let (busy_id, _, busy_in) = env.spawn_gated(&caller, true).await;
    submit_follow_up(&env.server, &busy_id, "busy").await;
    busy_in.notified().await;
    assert!(
        mcp.err("session_switch_runtime", sw_args(&busy_id.0, "agy"))
            .await
            .contains("回合运行中")
    );

    let (arch_id, arch_p) = env.seed(Some(&caller), "a", "b");
    tiechui_session::update_meta(&arch_p, |m| m.archived_at = Some(10)).unwrap();
    let (fid, _) = env.seed(None, "f", "g");
    for (args, needle) in [
        (sw_args(&caller.0, "agy"), "current session"),
        (sw_args(&fid, "agy"), "not dispatched"),
        (sw_args(&arch_id, "agy"), "archived"),
        (sw_args(&cid, "   "), "must not be empty"),
        (
            json!({"session_id": &cid, "runtime": "chui", "model": " "}),
            "must not be empty",
        ),
    ] {
        assert!(
            mcp.err("session_switch_runtime", args)
                .await
                .contains(needle)
        );
    }
    assert!(
        env.server.live(&ThreadId(arch_id)).is_err() && env.server.live(&ThreadId(fid)).is_err()
    );

    let prov = InMemoryProvider::new(vec![]);
    let (nat_id, nat_live) = env
        .native(prov.clone(), None, true, |sid, reg| {
            env.rules_tools(sid, reg, true)
        })
        .await;
    let (tid, _) = env.seed(Some(&nat_id), "u", "r");
    for (i, (tool, args)) in [
        ("session_stop", json!({"session_id": &tid})),
        ("session_switch_runtime", sw_args(&tid, "agy")),
    ]
    .into_iter()
    .enumerate()
    {
        prov.push(NativeAction::ToolCalls(vec![tc(
            &format!("c-{i}"),
            tool,
            args,
        )]));
        prov.push(NativeAction::Text("ok"));
        submit_follow_up(&env.server, &nat_id, tool).await;
        wait_for(&nat_live, |pr| pr.has_pending_approval()).await;
        let asked = lock(&nat_live.projection)
            .core()
            .snapshot()
            .into_iter()
            .rev()
            .find_map(|e| match e.event {
                EventKind::ApprovalRequested {
                    request: ApprovalRequest::Permission { tool, .. },
                    ..
                } => Some(tool),
                _ => None,
            });
        assert_eq!(asked.as_deref(), Some(tool));
        allow_next_approval(&env.server, &nat_id, &nat_live).await;
        wait_for(&nat_live, |pr| {
            pr.core().completed_turns().len() > i && pr.state() == LiveState::Idle
        })
        .await;
    }
}

enum MatrixCaller<'a> {
    Mcp(Mcp<'a>),
    Native(&'a Server, ThreadId, Arc<Live>, Arc<InMemoryProvider>),
}

impl MatrixCaller<'_> {
    async fn call(&self, name: &str, args: Value) -> Value {
        match self {
            Self::Mcp(m) => m.ok(name, args).await.1,
            Self::Native(s, tid, live, prov) => {
                let cid = format!("m-{}", tiechui_session::new_id());
                prov.push(NativeAction::ToolCalls(vec![tc(&cid, name, args)]));
                prov.push(NativeAction::Text("ok"));
                submit_follow_up(s, tid, name).await;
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
                wait_for(live, |p| find(p).is_some()).await;
                serde_json::from_str(&find(&lock(&live.projection)).unwrap()).unwrap()
            }
        }
    }
}

fn codex_steps(thread: &str, resume: bool, extra: Vec<Value>) -> Vec<Value> {
    let mut s = codex_handshake_steps(thread);
    if resume {
        s[3]["expect"]["method"] = json!("thread/resume");
    }
    s.extend(extra);
    s
}

fn write_matrix_scripts(root: &Path, target: &str, phase: &str, switch: &str) {
    match (target, phase) {
        ("codex", "models") => {
            let mut s = codex_handshake_steps("_")[..3].to_vec();
            s.extend([
                pj(r#"{"expect":{"method":"model/list"}}"#),
                codex_handshake_steps("_")[6].clone(),
            ]);
            write_ndjson(&root.join("codex.ndjson"), &s);
        }
        ("codex", "start") => {
            let mut ex = codex_turn_start("thr-target", "step-1", "t1");
            ex.extend([pj(r#"{"emit":{"method":"item/completed","params":{"threadId":"thr-target","turnId":"t1","item":{"type":"agentMessage","id":"am1","text":"codex-reply"}}}}"#), codex_turn_done("thr-target", "t1")]);
            write_ndjson(
                &root.join("codex.ndjson"),
                &codex_steps("thr-target", false, ex),
            );
        }
        ("codex", "send") => {
            let mut ex = codex_turn_start("thr-target", "", "t2");
            ex[0]["expect"] = json!({"method": "turn/start"});
            ex.extend([pj(r#"{"expect":{"method":"turn/interrupt"}}"#), pj(r#"{"emit":{"id":"$id","result":{}}}"#), pj(r#"{"emit":{"method":"turn/completed","params":{"threadId":"thr-target","turn":{"id":"t2","items":[],"status":"interrupted"}}}}"#)]);
            write_ndjson(
                &root.join("codex.ndjson"),
                &codex_steps("thr-target", true, ex),
            );
        }
        ("claude", "send") => {
            let mut s = claude_init("claude-fake");
            s.extend(claude_turn("m2", None));
            write_ndjson(&root.join("claude.ndjson"), &s);
        }
        (_, "switch") => {
            if target == "codex" {
                write_ndjson(
                    &root.join("codex.ndjson"),
                    &codex_steps("thr-target", true, vec![]),
                );
            } else if switch == "codex" {
                write_ndjson(&root.join("codex.ndjson"), &codex_handshake_steps("thr-sw"));
            }
            if target == "claude" {
                write_ndjson(&root.join("claude.ndjson"), &claude_init("claude-fake"));
            }
        }
        _ => {}
    }
}

async fn open_matrix_caller<'a>(env: &'a Env, rt: &str) -> MatrixCaller<'a> {
    if rt == "chui" {
        let prov = InMemoryProvider::new(vec![]);
        let (tid, live) = env
            .native(prov.clone(), None, true, |sid, reg| {
                env.rules_tools(sid, reg, false)
            })
            .await;
        return MatrixCaller::Native(&env.server, tid, live, prov);
    }
    let (tid, _) = env.open(Some(rt), "rules", true).await;
    MatrixCaller::Mcp(Mcp::from_token(
        &env.server,
        env.server.builtin_mcp.lease_token(&tid).unwrap(),
    ))
}

async fn run_matrix_row(caller_rt: &str, target_rt: &str, switch_rt: &str) {
    let mut cl1 = claude_init("claude-fake");
    cl1.extend(claude_turn("m1", Some("claude-reply")));
    let env = Env::new(Some(&codex_handshake_steps("thr-caller")), Some(&cl1));
    fs::write(env.root.join("agy-scenario.json"), r#"{"cliVersion":"1.5.14","useGlobalTurnCounter":true,"turns":[{"steps":[{"notify":{"params":{"update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"agy-reply"}}}}}]},{"steps":[{"waitCancel":true}]}]}"#).unwrap();

    let caller = open_matrix_caller(&env, caller_rt).await;
    write_matrix_scripts(&env.root, target_rt, "models", switch_rt);
    let ov = caller.call("session_targets", json!({})).await;
    assert!(
        ov["runtimes"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["id"] == target_rt && r["available"] == json!(true))
    );
    assert_eq!(
        caller
            .call("session_targets", json!({"runtime": target_rt}))
            .await["runtime"],
        json!(target_rt)
    );

    write_matrix_scripts(&env.root, target_rt, "start", switch_rt);
    let st = caller
        .call(
            "session_start",
            json!({"prompt": "step-1", "runtime": target_rt, "worktree": false}),
        )
        .await;
    let cid = st["session_id"].as_str().unwrap().to_owned();
    let ctid = ThreadId(cid.clone());
    assert_eq!(st["runtime"], json!(target_rt));
    wait_until(
        || env.server.live(&ctid).is_err(),
        "auto-close after turn 1",
    )
    .await;

    let r1 = caller
        .call("session_read", json!({"session_id": &cid}))
        .await;
    assert_eq!(r1["turns"][0]["user"], json!("step-1"));
    assert!(r1["turns"][0]["reply"].as_str().unwrap().contains("reply"));

    write_matrix_scripts(&env.root, target_rt, "send", switch_rt);
    assert_eq!(
        caller
            .call(
                "session_send",
                json!({"session_id": &cid, "message": "hold"})
            )
            .await["delivered"],
        json!("sent")
    );
    if let Ok(live) = env.server.live(&ctid) {
        wait_for(&live, |p| p.state() == LiveState::Running).await;
    }
    assert_eq!(
        caller
            .call("session_stop", json!({"session_id": &cid}))
            .await,
        stopped_one(&cid, true, &[])
    );
    wait_until(|| env.server.live(&ctid).is_err(), "auto-close after stop").await;

    write_matrix_scripts(&env.root, target_rt, "switch", switch_rt);
    let sw = caller
        .call("session_switch_runtime", sw_args(&cid, switch_rt))
        .await;
    assert_eq!(
        (&sw["session_id"], &sw["runtime"]),
        (&json!(&cid), &json!(switch_rt))
    );
    let r2 = caller
        .call("session_read", json!({"session_id": &cid}))
        .await;
    assert_eq!(
        (&r2["session_id"], &r2["runtime"], &r2["turns"][0]["user"]),
        (&json!(&cid), &json!(switch_rt), &json!("step-1"))
    );
    env.server.shutdown_all().await;
}

#[tokio::test]
async fn session_orchestration_matrix_chui() {
    run_matrix_row("chui", "codex", "agy").await;
}

#[tokio::test]
async fn session_orchestration_matrix_codex() {
    run_matrix_row("codex", "claude", "agy").await;
}

#[tokio::test]
async fn session_orchestration_matrix_claude() {
    run_matrix_row("claude", "agy", "codex").await;
}

#[tokio::test]
async fn session_orchestration_matrix_agy() {
    run_matrix_row("agy", "codex", "chui").await;
}
