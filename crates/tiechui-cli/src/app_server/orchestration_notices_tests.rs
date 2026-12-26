#![cfg(all(unix, feature = "workspace", feature = "fake-runtime"))]

use std::collections::HashSet;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};
use tiechui_protocol::app::LiveState;
use tiechui_protocol::{
    BackgroundNotification, EventKind, NotificationItem, NotificationOutcome, NotificationSource,
    Op, SHELLS_EVENT, SUBAGENTS_EVENT, SubagentsView, ThreadId, Turn,
};
use tiechui_runtime::BackgroundWork;
use tiechui_session::{SessionOrigin, SessionStore, update_meta};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

use super::super::{
    AttachHolder, ClientRequest, Live, ReplaceKeeper, Server, SessionConfigParams, SwitchTarget,
    auto_archive,
    bot_sessions::{
        bot_permission_tests::{
            codex_handshake_steps, codex_turn_done, codex_turn_start, install_fake_agy,
            install_fake_codex_script, open_live_with_mode,
        },
        ensure_target_open, find_session_file_sync,
    },
    bot_worktrees::bot_permission_tests::inner::init_repo_and_project,
    bots, canonical_session_path, check_switch_safety,
    delivery::tests::{
        InMemoryProvider, NativeAction, allow_next_approval, attach_in_memory_native,
        server_with_bin, setup_bin_env, submit_follow_up,
    },
    is_reload_busy, is_session_busy_or_waiting, lock,
    orchestration::tests::{Mcp, create_bot, grant_bot_project, lease_mcp, new_store},
    tests::isolated_home_child_with,
    wait_projection,
};
use super::{NoticeRequester, send_tracked};

const SECRET_BODY: &str = "SECRET_TARGET_BODY_9911";
const SECRET_TITLE: &str = "SECRET_TARGET_TITLE_8822";

struct Env {
    _dir: tempfile::TempDir,
    home: PathBuf,
    proj: PathBuf,
    bin: PathBuf,
    agy_log: PathBuf,
    server: Arc<Server>,
}

impl Env {
    fn new(text: &str, codex_steps: Option<&[Value]>) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let home = root.join("home");
        let (proj, bin) = setup_bin_env(root, &home);
        let agy_log = install_fake_agy(root, &bin);
        let turn = |s: &str| json!({"steps": [{"notify": {"params": {"update": {"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": s}}}}}]});
        let sc =
            json!({"cliVersion": "1.5.14", "turns": [turn(text), turn("ack-1"), turn("ack-2")]});
        fs::write(root.join("agy-scenario.json"), sc.to_string()).unwrap();
        if let Some(steps) = codex_steps {
            let _ = install_fake_codex_script(root, &bin, steps);
        }
        Self {
            server: server_with_bin(&home, &bin),
            _dir: dir,
            home,
            proj,
            bin,
            agy_log,
        }
    }

    fn hold(&self, live: &Live) -> u64 {
        let (cid, _out, _rx) = self.server.add_client();
        self.server.attach_holder(live, cid);
        cid
    }

    fn mcp(&self, id: &ThreadId) -> (Mcp<'_>, Arc<super::super::builtin_mcp::BuiltinMcpLease>) {
        lease_mcp(&self.server, &id.0, &self.proj)
    }

    async fn native_raw(
        &self,
        origin: Option<&ThreadId>,
        actions: Vec<NativeAction>,
        held: bool,
        bg: Option<BackgroundWork>,
    ) -> (ThreadId, Arc<Live>, u64, Arc<InMemoryProvider>) {
        let prov = InMemoryProvider::new(actions);
        let orig = origin.map(|id| SessionOrigin {
            session_id: id.0.clone(),
            bot_id: None,
        });
        let (s, h, p, pr) = (&self.server, &self.home, &self.proj, Arc::clone(&prov));
        let (tid, live) = attach_in_memory_native(s, h, p, pr, orig, bg).await;
        let cid = if held { self.hold(&live) } else { 0 };
        (tid, live, cid, prov)
    }

    async fn spawn_gated(
        &self,
        origin: Option<&ThreadId>,
        tail: Vec<NativeAction>,
        held: bool,
    ) -> (ThreadId, Arc<Live>, u64, Arc<Notify>, Arc<Notify>) {
        let (entered, release) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
        let mut actions = vec![NativeAction::WaitAndText(
            entered.clone(),
            release.clone(),
            "done",
        )];
        actions.extend(tail);
        let (tid, live, cid, _) = self.native_raw(origin, actions, held, None).await;
        (tid, live, cid, entered, release)
    }

    async fn open_agy(&self, cwd: &Path, held: bool) -> (ThreadId, Arc<Live>, u64) {
        let (tid, live) = open_live_with_mode(&self.server, Some("agy"), cwd.into(), "rules").await;
        let cid = if held { self.hold(&live) } else { 0 };
        (tid, live, cid)
    }

    async fn set_paused(&self, tid: &ThreadId, paused: bool) {
        let op = Op::SetQueuePaused { paused };
        self.server.submit(tid, op).await.unwrap();
    }

    async fn close(&self, cid: u64, tid: &ThreadId) {
        self.server.close_for_client(cid, 1, tid, false).await;
    }

    async fn trash(&self, path: &Path) {
        let arg = json!({"path": path.display().to_string()});
        let _ = self.server.trash(arg).await.unwrap();
    }

    async fn reload(&self, tid: &ThreadId, client_id: u64, seq: u64) -> Arc<Live> {
        let req = ClientRequest { client_id, seq };
        self.server.reload_for(tid, Some(req)).await.unwrap()
    }

    async fn switch_rt(&self, tid: &ThreadId, client_id: u64, seq: u64, rt: &str) -> bool {
        let req = ClientRequest { client_id, seq };
        let cfg = SessionConfigParams::default();
        self.server
            .switch_runtime(Some(req), ReplaceKeeper::Client(req), tid, rt.into(), cfg)
            .await
            .is_ok()
    }

    fn emit(&self, tid: &ThreadId, ev: EventKind) {
        self.server.emit_synthetic_event(tid, ev);
    }

    async fn track(&self, t: (&ThreadId, &Arc<Live>), caller: &ThreadId, bot: Option<String>) {
        let req = Some(NoticeRequester {
            session_id: caller.clone(),
            bot_id: bot,
        });
        send_tracked(&self.server, &caller.0, t.0, t.1, "msg".into(), false, req)
            .await
            .unwrap();
    }

    async fn wait_closed(&self, id: &ThreadId, path: &Path, msg: &str) {
        let done = || self.server.live(id).is_err() && persisted_notices(path).len() == 1;
        wait_until(done, msg).await;
    }
}

fn reply(s: &'static str) -> Vec<NativeAction> {
    vec![NativeAction::Text(s)]
}

async fn start_rt(mcp: &Mcp<'_>, rt: &str, prompt: &str, title: Option<String>) -> ThreadId {
    let mut args = json!({"prompt": prompt, "runtime": rt, "worktree": false});
    if let Some(t) = title {
        args["title"] = json!(t);
    }
    let out = mcp.ok("session_start", args).await.1;
    ThreadId(out["session_id"].as_str().unwrap().into())
}

async fn send_msg(mcp: &Mcp<'_>, target: &ThreadId, msg: &str) {
    let args = json!({"session_id": &target.0, "message": msg});
    let _ = mcp.ok("session_send", args).await;
}

pub(in crate::app_server) fn notices_of(turns: &[Turn]) -> Vec<BackgroundNotification> {
    turns
        .iter()
        .flat_map(|t| &t.items)
        .filter_map(BackgroundNotification::from_item)
        .collect()
}

fn live_notices(live: &Live) -> Vec<BackgroundNotification> {
    notices_of(lock(&live.projection).core().completed_turns())
}

fn persisted_notices(path: &Path) -> Vec<BackgroundNotification> {
    let store = SessionStore::open_read_only(path, &CancellationToken::new()).unwrap();
    notices_of(&tiechui_runtime::turns(&store))
}

async fn expect_notice(live: &Live, count: usize) -> NotificationItem {
    let pred = |p: &super::super::projection::Projection| {
        notices_of(p.core().completed_turns()).len() >= count && p.state() == LiveState::Idle
    };
    tokio::time::timeout(Duration::from_secs(4), wait_projection(live, pred))
        .await
        .expect("timed out waiting for notice")
        .unwrap();
    live_notices(live).pop().unwrap().notifications.remove(0)
}

async fn wait_idle_turns(live: &Live, min: usize) {
    let pred = |p: &super::super::projection::Projection| {
        p.core().completed_turns().len() >= min && p.state() == LiveState::Idle
    };
    wait_projection(live, pred).await.unwrap();
}

pub(in crate::app_server) async fn wait_until(mut cond: impl FnMut() -> bool, msg: &str) {
    let fut = async {
        while !cond() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(20), fut)
        .await
        .expect(msg);
}

async fn assert_no_notice(live: &Live, expected: usize) {
    tokio::time::sleep(Duration::from_millis(650)).await;
    assert_eq!(live_notices(live).len(), expected);
}

async fn interrupt_open_turn(env: &Env, tid: &ThreadId, live: &Live) {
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
        .submit(tid, Op::Interrupt { turn_id })
        .await
        .unwrap();
}

fn codex_any_turn_start(thread: &str, turn: &str) -> [Value; 3] {
    [
        json!({"expect": {"method": "turn/start"}}),
        json!({"emit": {"id": "$id", "result": {"turn": {"id": turn, "items": [], "status": "inProgress"}}}}),
        json!({"emit": {"method": "turn/started", "params": {"threadId": thread, "turn": {"id": turn, "items": [], "status": "inProgress"}}}}),
    ]
}

fn codex_plan_approval_steps(thread: &str) -> Vec<Value> {
    let mut s = codex_handshake_steps(thread);
    s.extend(codex_any_turn_start(thread, "t1"));
    s.extend([
        json!({"emit": {"method": "turn/plan/updated", "params": {"threadId": thread, "turnId": "t1", "plan": [
            {"step": "done", "status": "completed"}, {"step": "todo", "status": "pending"}, {"step": "doing", "status": "inProgress"}
        ]}}}),
        json!({"emit": {"id": 9, "method": "item/commandExecution/requestApproval", "params": {"threadId": thread, "turnId": "t1", "itemId": "c9", "command": "echo hi"}}}),
        json!({"expect": {"id": 9, "result": {"decision": "accept"}}}),
        codex_turn_done(thread, "t1"),
    ]);
    s.extend(codex_turn_start(thread, "user-own-turn", "t2"));
    s.push(codex_turn_done(thread, "t2"));
    s
}

pub(in crate::app_server) fn subagents_view_event(
    session_id: &str,
    state: &str,
    pending_notifications: u64,
) -> EventKind {
    let data = json!({
        "records": [{"id": "d1", "session_id": session_id, "mode": "parallel", "background": true, "started_at": 1,
            "tasks": [{"id": "a1", "background": true, "agent": "explorer", "task": "k", "state": state,
                "output": "", "thinking": "", "diagnostic": null, "output_path": null, "thinking_path": null,
                "usage": {"input": 0, "output": 0, "cache_read": 0, "cache_write": 0}, "turns": 1, "model": "m1"}]}],
        "open": false, "pending_notifications": pending_notifications
    });
    assert!(serde_json::from_value::<SubagentsView>(data.clone()).is_ok());
    EventKind::Extension {
        name: SUBAGENTS_EVENT.into(),
        data,
    }
}

pub(in crate::app_server) fn ext_subagent_turn_event(running: bool) -> EventKind {
    let (id, state) = if running {
        ("t-sub-run", "running")
    } else {
        ("t-sub-done", "completed")
    };
    let turn: Turn = serde_json::from_value(json!({
        "id": id, "status": "completed", "started_at": 0,
        "items": [{"kind": "runtime.subagent_status", "id": "subagent:ext-a1",
            "parent_call_id": "c1", "agent_id": "ext-a1", "state": state}]
    }))
    .unwrap();
    EventKind::TurnCompleted { turn }
}

fn assert_clean_batch(
    live: &Live,
    children: &[ThreadId],
    ext: bool,
    log: &Path,
    prov: &InMemoryProvider,
) {
    let bg = live_notices(live);
    assert_eq!((bg.len(), bg[0].notifications.len()), (1, 3), "ext={ext}");
    let ids: HashSet<&str> = children.iter().map(|t| t.0.as_str()).collect();
    for item in &bg[0].notifications {
        let rt = item.detail.as_ref().and_then(|d| d.runtime.as_deref());
        assert_eq!(item.source, NotificationSource::Session);
        assert_eq!(item.outcome, NotificationOutcome::Completed);
        assert!(item.name.is_none() && item.summary.is_empty() && rt == Some("agy"));
        let raw = serde_json::to_string(item).unwrap();
        assert!(
            ids.contains(item.task_id.as_str())
                && !raw.contains(SECRET_BODY)
                && !raw.contains(SECRET_TITLE)
        );
    }
    let hits: Vec<String> = if ext {
        fs::read_to_string(log)
            .unwrap()
            .lines()
            .filter(|l| l.contains("Dispatched session finished"))
            .map(str::to_owned)
            .collect()
    } else {
        prov.prompts()
    };
    assert_eq!(hits.len(), 1);
    assert!(!hits[0].contains(SECRET_BODY) && !hits[0].contains(SECRET_TITLE));
}

#[tokio::test]
async fn session_notice_three_dispatched_wake_caller_once_for_native_and_external() {
    for ext in [false, true] {
        let env = Env::new(SECRET_BODY, None);
        let (caller_id, caller_live, prov) = if ext {
            let (id, live, _) = env.open_agy(&env.proj, true).await;
            (id, live, InMemoryProvider::new(vec![]))
        } else {
            let (id, live, _, p) = env.native_raw(None, reply("ack"), true, None).await;
            (id, live, p)
        };
        let (mcp, _lease) = env.mcp(&caller_id);
        let mut children = Vec::new();
        for i in 0..3 {
            children.push(start_rt(&mcp, "agy", "work", Some(format!("{SECRET_TITLE}-{i}"))).await);
        }
        let _ = expect_notice(&caller_live, 1).await;
        assert_clean_batch(&caller_live, &children, ext, &env.agy_log, &prov);
        for child in &children {
            wait_until(|| env.server.live(child).is_err(), "child auto-close").await;
            assert!(find_session_file_sync(&env.home, &child.0, &CancellationToken::new()).is_ok());
        }
        env.server.shutdown_all().await;
    }
}

#[tokio::test]
async fn session_notice_caller_closed_archived_deleted_and_bot_fallbacks() {
    for case in ["closed", "archived", "deleted"] {
        let env = Env::new("ok", None);
        let (caller_id, caller_live, _) = env.open_agy(&env.proj, false).await;
        let path = caller_live.path.clone();
        let (mcp, _lease) = env.mcp(&caller_id);
        let (child, child_live, _, entered, release) =
            env.spawn_gated(Some(&caller_id), vec![], false).await;
        send_msg(&mcp, &child, "gated").await;
        entered.notified().await;
        env.server.arm_headless_idle_close(&child, &child_live);
        env.server.force_close(&caller_id).await;
        if case == "archived" {
            update_meta(&path, |m| m.archived_at = Some(100)).unwrap();
        } else if case == "deleted" {
            fs::remove_file(&path).unwrap();
        }
        release.notify_one();
        wait_until(|| env.server.live(&child).is_err(), "child auto-close").await;
        if case == "closed" {
            env.wait_closed(&caller_id, &path, "closed").await;
            assert_eq!(
                persisted_notices(&path)[0].notifications[0].task_id,
                child.0
            );
        } else {
            tokio::time::sleep(Duration::from_millis(650)).await;
            assert!(env.server.live(&caller_id).is_err());
            assert!(if case == "archived" {
                persisted_notices(&path).is_empty()
            } else {
                !path.exists()
            });
        }
        env.server.shutdown_all().await;
    }
    verify_bot_fallback_and_pause().await;
}

async fn verify_bot_fallback_and_pause() {
    let env = Env::new("ok", Some(&codex_plan_approval_steps("thr-bot-wt")));
    init_repo_and_project(&env.home, &env.proj);
    let bots_reg = env.server.workspace.bots().unwrap();
    let exe = bots::resolve_chui_exe();
    let bot = create_bot(&env.server, "NoticeBot");
    grant_bot_project(&env.home, &bot.id, &env.proj, "yolo");
    let update_bot = |p: Value| {
        bots_reg
            .update(&serde_json::from_value(p).unwrap(), &exe)
            .unwrap()
    };
    let bot = update_bot(json!({"bot_id": &bot.id, "runtime": "agy", "model": null}));
    let main_id = bots::ensure_bot_main_chat(&env.server, &bot).await.unwrap();
    let (main_live, _) = ensure_target_open(&env.server, &main_id).await.unwrap();
    env.hold(&main_live);

    let (add_id, add_live, _) = env.open_agy(&bot.path, false).await;
    let (mcp, _lease) = lease_mcp(&env.server, &add_id.0, &bot.path);
    let args =
        json!({"prompt": "work", "project": "bot-repo", "runtime": "codex", "worktree": true});
    let started = mcp.ok("session_start", args).await.1;
    let child_id = ThreadId(started["session_id"].as_str().unwrap().into());
    let wt_path = PathBuf::from(started["cwd"].as_str().unwrap());
    let child_live = env.server.live(&child_id).unwrap();
    wait_projection(&child_live, |p| p.has_pending_approval())
        .await
        .unwrap();
    env.server.force_close(&add_id).await;
    fs::remove_file(&add_live.path).unwrap();
    allow_next_approval(&env.server, &child_id, &child_live).await;

    assert_eq!(expect_notice(&main_live, 1).await.task_id, child_id.0);
    let wt = tiechui_workspace::session_worktree(&env.home, &wt_path).unwrap();
    assert_eq!(wt.coordinator_session_id.as_ref(), Some(&main_id));

    let (other_id, _, _) = env.open_agy(&env.proj, false).await;
    let (main_mcp, _l2) = lease_mcp(&env.server, &main_id.0, &bot.path);
    send_msg(&main_mcp, &other_id, "hi").await;
    assert_no_notice(&main_live, 1).await;

    for disable_host in [false, true] {
        update_bot(json!({"bot_id": &bot.id, "paused": !disable_host}));
        if disable_host {
            let (off_id, off_live, _) = env.open_agy(&env.proj, false).await;
            env.track((&off_id, &off_live), &main_id, Some(bot.id.clone()))
                .await;
            let cfg = "model = \"alpha/m1\"\n[bots]\nenabled = false\n";
            fs::write(env.home.join("config.toml"), cfg).unwrap();
        } else {
            let args =
                json!({"prompt": "p", "project": "bot-repo", "runtime": "agy", "worktree": false});
            let _ = main_mcp.ok("session_start", args).await;
        }
        assert_no_notice(&main_live, 1).await;
    }
    env.server.shutdown_all().await;
}

#[tokio::test]
async fn session_notice_approval_user_turn_removed_queue_and_stop_paths() {
    let env = Env::new("ok", Some(&codex_plan_approval_steps("thr-appr")));
    let (caller_id, caller_live, _, provider) = env.native_raw(None, vec![], true, None).await;
    let (mcp, _lease) = env.mcp(&caller_id);

    let child = start_rt(&mcp, "codex", "approval", None).await;
    let child_live = env.server.live(&child).unwrap();
    env.hold(&child_live);
    wait_projection(&child_live, |p| p.has_pending_approval())
        .await
        .unwrap();
    assert_no_notice(&caller_live, 0).await;

    allow_next_approval(&env.server, &child, &child_live).await;
    let item = expect_notice(&caller_live, 1).await;
    assert_eq!(item.outcome, NotificationOutcome::Completed);
    assert_eq!(item.detail.as_ref().and_then(|d| d.open_steps), Some(2));
    assert!(item.summary.is_empty() && provider.prompts()[0].contains("open_steps: 2"));

    submit_follow_up(&env.server, &child, "user-own-turn").await;
    wait_idle_turns(&child_live, 2).await;
    assert_no_notice(&caller_live, 1).await;

    env.set_paused(&child, true).await;
    send_msg(&mcp, &child, "will-remove").await;
    let message_id = lock(&child_live.projection).core().queue_state().1[0]
        .message_id
        .clone();
    let del = Op::DeleteQueued { message_id };
    env.server.submit(&child, del).await.unwrap();
    env.set_paused(&child, false).await;
    assert_no_notice(&caller_live, 1).await;

    let expected = verify_stop_cases(&env, (&caller_id, &caller_live), &mcp, 1).await;
    verify_failed_and_steered(&env, (&caller_id, &caller_live), &mcp, expected).await;
    env.server.shutdown_all().await;
}

async fn verify_stop_cases(
    env: &Env,
    (caller_id, caller_live): (&ThreadId, &Live),
    mcp: &Mcp<'_>,
    mut expected: usize,
) -> usize {
    let check_stopped = |last: NotificationItem, id: &ThreadId| {
        assert_eq!(last.task_id, id.0);
        assert_eq!(last.outcome, NotificationOutcome::Stopped);
    };
    for action in ["interrupt", "close", "delete", "cancel"] {
        let (child_id, child_live, cid, entered, _rel) =
            env.spawn_gated(Some(caller_id), vec![], true).await;
        send_msg(mcp, &child_id, "slow").await;
        entered.notified().await;
        match action {
            "interrupt" => interrupt_open_turn(env, &child_id, &child_live).await,
            "close" => env.close(cid, &child_id).await,
            "delete" => env.trash(&child_live.path).await,
            _ => {
                let notices = &env.server.orchestration.notices;
                notices.cancel_for_caller(&child_id, caller_id);
                interrupt_open_turn(env, &child_id, &child_live).await;
                assert_no_notice(caller_live, expected).await;
                continue;
            }
        }
        expected += 1;
        check_stopped(expect_notice(caller_live, expected).await, &child_id);
    }

    let (closed_id, closed_live, closed_cid, _) =
        env.native_raw(Some(caller_id), vec![], true, None).await;
    env.set_paused(&closed_id, true).await;
    send_msg(mcp, &closed_id, "queued").await;
    env.close(closed_cid, &closed_id).await;
    assert!(env.server.live(&closed_id).is_err());
    assert_no_notice(caller_live, expected).await;
    env.trash(&closed_live.path).await;
    expected += 1;
    check_stopped(expect_notice(caller_live, expected).await, &closed_id);
    expected
}

async fn verify_failed_and_steered(
    env: &Env,
    (caller_id, caller_live): (&ThreadId, &Live),
    mcp: &Mcp<'_>,
    mut expected: usize,
) {
    let fail = vec![NativeAction::Fail("boom")];
    let (fail_id, _, _, _) = env.native_raw(Some(caller_id), fail, true, None).await;
    send_msg(mcp, &fail_id, "fail").await;
    expected += 1;
    assert_eq!(
        expect_notice(caller_live, expected).await.outcome,
        NotificationOutcome::Failed
    );

    for user_opened in [false, true] {
        let (steer_id, _, _, entered, release) =
            env.spawn_gated(Some(caller_id), reply("s2"), true).await;
        if user_opened {
            submit_follow_up(&env.server, &steer_id, "user-started").await;
        } else {
            send_msg(mcp, &steer_id, "m1").await;
        }
        entered.notified().await;
        send_msg(mcp, &steer_id, "m2").await;
        release.notify_one();
        expected += 1;
        let _ = expect_notice(caller_live, expected).await;
        let batch = &live_notices(caller_live).pop().unwrap().notifications;
        assert_eq!((batch.len(), &batch[0].task_id), (1, &steer_id.0));
    }
}

#[tokio::test]
async fn session_notice_rest_checks_subagents_bg_work_and_failed_queue() {
    let env = Env::new("ok", None);
    let (caller_id, caller_live, _, _) = env.native_raw(None, vec![], true, None).await;
    let (mcp, _lease) = env.mcp(&caller_id);

    for (idx, case) in ["native", "ext", "pending"].into_iter().enumerate() {
        let (cid, clive, _, _) = env
            .native_raw(Some(&caller_id), reply("done"), true, None)
            .await;
        let (run_ev, done_ev, min) = match case {
            "native" => (
                subagents_view_event(&cid.0, "Running", 0),
                subagents_view_event(&cid.0, "Completed", 0),
                1,
            ),
            "ext" => (
                ext_subagent_turn_event(true),
                ext_subagent_turn_event(false),
                2,
            ),
            _ => (
                subagents_view_event(&cid.0, "Completed", 1),
                subagents_view_event(&cid.0, "Completed", 0),
                1,
            ),
        };
        env.emit(&cid, run_ev);
        if case == "pending" {
            assert_eq!(check_switch_safety(&clive, SwitchTarget::Branch), Ok(()));
            assert_eq!(check_switch_safety(&clive, SwitchTarget::Runtime), Ok(()));
            assert!(is_session_busy_or_waiting(&clive));
        }
        send_msg(&mcp, &cid, "work").await;
        wait_idle_turns(&clive, min).await;
        assert_no_notice(&caller_live, idx).await;
        env.emit(&cid, done_ev);
        assert_eq!(expect_notice(&caller_live, idx + 1).await.task_id, cid.0);
    }

    verify_non_blocking_rest_and_unheld_external(&env, &caller_id, &caller_live, &mcp).await;
    env.server.shutdown_all().await;
}

async fn verify_non_blocking_rest_and_unheld_external(
    env: &Env,
    caller_id: &ThreadId,
    caller_live: &Live,
    mcp: &Mcp<'_>,
) {
    let (shell_id, _, _, _) = env
        .native_raw(Some(caller_id), reply("sh"), true, None)
        .await;
    env.emit(
        &shell_id,
        EventKind::Extension {
            name: SHELLS_EVENT.into(),
            data: json!({"tasks": [{"id": "sh1", "state": "running"}]}),
        },
    );
    send_msg(mcp, &shell_id, "bg shell").await;
    assert_eq!(expect_notice(caller_live, 4).await.task_id, shell_id.0);

    let bg = Some(BackgroundWork::new(true));
    let (bg_id, _, _, _) = env.native_raw(Some(caller_id), reply("bg"), true, bg).await;
    send_msg(mcp, &bg_id, "busy-bg-work").await;
    assert_eq!(expect_notice(caller_live, 5).await.task_id, bg_id.0);

    let (fq_id, _, _, entered, release) = env.spawn_gated(Some(caller_id), vec![], true).await;
    send_msg(mcp, &fq_id, "work").await;
    entered.notified().await;
    let q_ev: EventKind = serde_json::from_value(json!({
        "kind": "queue_updated", "steering": [], "paused": false,
        "follow_up": [{"message_id": "m-failed", "submission_id": "sub-failed",
            "content": [{"kind": "text", "text": "stuck"}],
            "target": {"runtime": "chui", "provider": "mem", "model": "m1", "runtime_options": {}},
            "state": "queued", "failure": "previous error"}]
    }))
    .unwrap();
    env.emit(&fq_id, q_ev);
    release.notify_one();
    assert_eq!(expect_notice(caller_live, 6).await.task_id, fq_id.0);

    let (ext_id, ext_live, _) = env.open_agy(&env.proj, false).await;
    env.emit(&ext_id, subagents_view_event(&ext_id.0, "Running", 0));
    env.track((&ext_id, &ext_live), caller_id, None).await;
    env.server.arm_headless_idle_close(&ext_id, &ext_live);
    wait_idle_turns(&ext_live, 1).await;
    assert!(env.server.live(&ext_id).is_ok());
    env.emit(&ext_id, subagents_view_event(&ext_id.0, "Completed", 0));
    assert_eq!(expect_notice(caller_live, 7).await.task_id, ext_id.0);
    wait_until(|| env.server.live(&ext_id).is_err(), "unheld ext closes").await;
}

async fn dispatch_closed_agy(env: &Env) -> (ThreadId, PathBuf, Arc<Notify>) {
    let (caller, live, _) = env.open_agy(&env.proj, false).await;
    let (child, _, _, entered, release) = env.spawn_gated(Some(&caller), vec![], true).await;
    let (mcp, _lease) = env.mcp(&caller);
    send_msg(&mcp, &child, "work").await;
    entered.notified().await;
    env.server.force_close(&caller).await;
    (caller, live.path.clone(), release)
}

#[tokio::test]
async fn session_notice_retry_backoff_and_attempt_cap() {
    let Some(_home) = isolated_home_child_with(
        "TC_SESSION_NOTICE_RETRY",
        "app_server::orchestration_notices::tests::session_notice_retry_backoff_and_attempt_cap",
        |cmd, _| {
            cmd.env("CHUI_SESSION_NOTICE_RETRY_MS", "30");
        },
    ) else {
        return;
    };
    let env = Env::new("ok", None);
    let agy = env.bin.join("agy");
    let set_agy = |ok: bool| {
        let mode = if ok { 0o755 } else { 0o000 };
        fs::set_permissions(&agy, fs::Permissions::from_mode(mode)).unwrap();
    };
    let pending = || env.server.orchestration.notices.pending_recipient_ids();
    let ((_, c1_path, r1), (c2, _, r2), (c3, c3_path, r3)) = (
        dispatch_closed_agy(&env).await,
        dispatch_closed_agy(&env).await,
        dispatch_closed_agy(&env).await,
    );

    set_agy(false);
    r1.notify_one();
    tokio::time::sleep(Duration::from_millis(120)).await;
    set_agy(true);
    wait_until(|| persisted_notices(&c1_path).len() == 1, "opens later").await;

    set_agy(false);
    r2.notify_one();
    wait_until(|| pending().contains(&c2.0), "enters pending").await;
    wait_until(|| !pending().contains(&c2.0), "gives up").await;
    set_agy(true);

    r3.notify_one();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(4);
    let mut killed = 0usize;
    loop {
        if env.server.live(&c3).is_ok() {
            env.server.force_close(&c3).await;
            killed += 1;
        }
        if killed > 0 && !pending().contains(&c3.0) {
            break;
        }
        assert!(tokio::time::Instant::now() < deadline, "killed={killed}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(persisted_notices(&c3_path).is_empty() && killed >= 2);
    env.server.shutdown_all().await;
}

#[tokio::test]
async fn session_notice_busy_caller_reload_switch_and_guards() {
    let mut codex_steps = codex_handshake_steps("thr-switch");
    codex_steps.extend(codex_any_turn_start("thr-switch", "ts1"));
    codex_steps.push(codex_turn_done("thr-switch", "ts1"));
    let env = Env::new("ok", Some(&codex_steps));

    let (nat_caller, nat_live, _, entered, release) =
        env.spawn_gated(None, reply("after"), true).await;
    let (nat_mcp, _l1) = env.mcp(&nat_caller);
    submit_follow_up(&env.server, &nat_caller, "own").await;
    entered.notified().await;
    let c1 = start_rt(&nat_mcp, "agy", "busy", None).await;
    wait_until(
        || env.server.live(&c1).is_err() && nat_live.inbox.has_pending(),
        "busy pending",
    )
    .await;
    assert!(nat_live.check_history_idle().is_ok());
    assert_no_notice(&nat_live, 0).await;
    release.notify_one();
    assert_eq!(expect_notice(&nat_live, 1).await.task_id, c1.0);

    verify_branch_switch_reads_inbox_first(&nat_live).await;

    let stale = new_store(&env.home, &env.proj, None);
    let (stale_id, stale_path) = (stale.header().id.clone(), stale.path().to_path_buf());
    drop(stale);
    let old_msg = json!({"id": "m-old", "parent_id": null, "timestamp": 1000, "kind": "message", "model": null, "message": {"role": "user", "content": [{"kind": "text", "text": "old"}]}});
    let prev = fs::read_to_string(&stale_path).unwrap();
    fs::write(&stale_path, format!("{prev}{old_msg}\n")).unwrap();

    let (ext_caller, ext_live, ext_client) = env.open_agy(&env.proj, true).await;
    let (ext_mcp, _l2) = env.mcp(&ext_caller);
    let c2 = start_rt(&ext_mcp, "agy", "reload", None).await;
    wait_until(|| ext_live.inbox.has_pending(), "pending before reload").await;

    assert!(is_session_busy_or_waiting(&ext_live) && is_reload_busy(&ext_live));
    assert!(
        check_switch_safety(&ext_live, SwitchTarget::Runtime).is_err()
            && ext_live.check_history_idle().is_err()
    );
    assert!(!env.switch_rt(&ext_caller, ext_client, 1, "codex").await);

    let cfg = "model = \"alpha/m1\"\n[sessions]\narchive_after_days = 1\n";
    fs::write(env.home.join("config.toml"), cfg).unwrap();
    let pending_ids = env.server.orchestration.notices.pending_recipient_ids();
    let run_archive = |ids: &HashSet<String>| {
        auto_archive::archive_before(&env.home, &[], ids, &CancellationToken::new()).unwrap()
    };
    assert!(
        pending_ids.contains(&ext_caller.0) && run_archive(&HashSet::from([stale_id])).is_empty()
    );
    let archived = run_archive(&pending_ids);
    assert!(
        archived.contains(&canonical_session_path(&stale_path))
            && !archived.contains(&canonical_session_path(&ext_live.path))
    );

    let reloaded = env.reload(&ext_caller, ext_client, 2).await;
    assert_eq!(expect_notice(&reloaded, 1).await.task_id, c2.0);
    verify_target_reload_and_switch(&env, &ext_caller, &reloaded, ext_client).await;
    env.server.shutdown_all().await;
}

async fn verify_branch_switch_reads_inbox_first(live: &Arc<Live>) {
    let item = serde_json::from_value(json!({
        "source": "session", "task_id": "c1", "outcome": "completed", "summary": "", "timestamp": 1
    }))
    .unwrap();
    let _rx = live.inbox.push_notice(tiechui_core::SessionNotice {
        text: "done".into(),
        item,
    });
    let live_hold = Arc::clone(live);
    let res = tokio::task::spawn_blocking(move || {
        let proj_guard = lock(&live_hold.projection);
        let (tx, rx) = std::sync::mpsc::channel();
        let live_bg = Arc::clone(&live_hold);
        let handle = std::thread::spawn(move || {
            tx.send(()).unwrap();
            check_switch_safety(&live_bg, SwitchTarget::Branch)
        });
        rx.recv().unwrap();
        std::thread::sleep(Duration::from_millis(30));
        live_hold.shutdown.cancel();
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        while live_hold.inbox.has_pending() {
            assert!(std::time::Instant::now() < deadline, "inbox cleared");
            std::thread::sleep(Duration::from_millis(10));
        }
        drop(proj_guard);
        handle.join().unwrap()
    })
    .await
    .unwrap();
    assert_eq!(res, Err("当前会话忙"));
}

async fn verify_target_reload_and_switch(
    env: &Env,
    caller_id: &ThreadId,
    caller_live: &Arc<Live>,
    caller_client: u64,
) {
    let cfg = SessionConfigParams {
        mode: Some("rules".into()),
        ..Default::default()
    };
    let orig = Some(SessionOrigin {
        session_id: caller_id.0.clone(),
        bot_id: None,
    });
    let (s, proj, h) = (&env.server, env.proj.clone(), AttachHolder::Headless);
    let (tid, tlive) = s
        .start_new(Some("agy"), proj, cfg, false, orig, h)
        .await
        .unwrap();
    let tcid = env.hold(&tlive);
    env.set_paused(&tid, true).await;
    let (mcp, _lease) = env.mcp(caller_id);
    send_msg(&mcp, &tid, "across-reload").await;
    let treloaded = env.reload(&tid, tcid, 1).await;
    wait_projection(&treloaded, |p| !p.core().queue_state().1.is_empty())
        .await
        .unwrap();

    assert!(env.switch_rt(caller_id, caller_client, 3, "codex").await);
    let switched = env.server.live(caller_id).unwrap();
    assert!(switched.runtime == "codex" && !Arc::ptr_eq(&switched, caller_live));

    env.set_paused(&tid, false).await;
    assert_eq!(expect_notice(&switched, 2).await.task_id, tid.0);

    let (close_id, close_live, close_cid) = env.open_agy(&env.proj, true).await;
    env.track((&tid, &treloaded), &close_id, None).await;
    wait_until(|| close_live.inbox.has_pending(), "pending").await;
    env.close(close_cid, &close_id).await;
    env.wait_closed(&close_id, &close_live.path, "explicit close")
        .await;
}
