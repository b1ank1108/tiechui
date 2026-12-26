#![allow(clippy::unwrap_used)]
#![cfg(feature = "workspace")]

use std::path::Path;

use serde_json::{Value, json};
use tiechui_protocol::{
    ApprovalDecision, ApprovalId, ApprovalRequest, EventKind, Item, SessionStarted, ThreadId,
};

use super::super::{
    bot_sessions::fold_snapshot_events,
    tests::sse_chat,
    worktree_tests::{init_repo, setup_mock_server_and_client, sse_tool_calls},
};

fn started_items(items: &[Item]) -> Vec<SessionStarted> {
    items.iter().filter_map(SessionStarted::from_item).collect()
}

#[tokio::test]
async fn session_dispatch_started_item_native_live_and_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let (home, proj) = (dir.path().join("home"), dir.path().join("proj"));
    tiechui_config::private::create_dir_all(&home).unwrap();
    init_repo(&proj);
    let args = json!({"prompt": "child native", "title": "Native Child", "worktree": true});
    let replies = vec![
        sse_tool_calls(&[("call-start", "session_start", args)]),
        sse_chat("ok"),
        sse_chat("ok"),
    ];
    let (_mock, mut client) = setup_mock_server_and_client(&home, replies).await;
    let open = json!({"cwd": &proj, "mode": "rules"});
    let snap: tiechui_protocol::app::Snapshot = client.call_ok("session/open", open).await;
    let (cid, cpath) = (snap.thread_id, snap.path);
    let uin = json!({
        "thread_id": &cid,
        "op": {"kind": "user_input", "delivery": "follow_up",
               "content": [{"kind": "text", "text": "open another session"}]}
    });
    let _: Value = client.call_ok("session/submit", uin).await;
    let aid = wait_session_start_approval(&mut client, &cid).await;
    let appr = json!({
        "thread_id": &cid,
        "op": {"kind": "approval_response", "approval_id": aid,
               "decision": ApprovalDecision::AllowOnce}
    });
    let _: Value = client.call_ok("session/submit", appr).await;
    let events = client.wait_turn_completed(&cid).await;
    let EventKind::TurnCompleted { turn } = events.last().unwrap() else {
        panic!("expected TurnCompleted");
    };
    let live = started_items(&turn.items);
    assert_eq!(live.len(), 1);
    assert_eq!(
        (&*live[0].title, &*live[0].runtime),
        ("Native Child", "chui")
    );
    assert!(live[0].branch.is_some());
    let _: Value = client
        .call_ok("session/close", json!({"thread_id": &cid}))
        .await;
    let re: tiechui_protocol::app::Snapshot = client
        .call_ok("session/open", json!({"path": &cpath}))
        .await;
    let replayed: Vec<SessionStarted> = fold_snapshot_events(&re.events)
        .turns
        .iter()
        .flat_map(|t| started_items(&t.items))
        .collect();
    assert_eq!(replayed, live);
    client.close().await;
}

async fn wait_session_start_approval(
    client: &mut super::super::tests::TestClient,
    caller_id: &ThreadId,
) -> ApprovalId {
    loop {
        match client.next_event(caller_id).await {
            EventKind::ApprovalRequested {
                approval_id,
                request: ApprovalRequest::Permission { tool, .. },
                ..
            } => {
                assert_eq!(tool, "session_start");
                return approval_id;
            }
            EventKind::TurnCompleted { turn } => {
                panic!("expected approval for session_start in rules mode: {turn:?}");
            }
            _ => {}
        }
    }
}

#[cfg(all(unix, feature = "fake-runtime"))]
mod unix_dispatch_tests {
    use std::collections::BTreeMap;
    use std::fs;
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::time::Duration;

    use tiechui_protocol::{
        BotProjectEntry, DEFAULT_RUNTIME, InputContent, InputDelivery, Op, PERMISSION_MODE_EVENT,
        RuntimeOptions, ThinkingLevel, app::LiveState,
    };
    use tiechui_session::{SessionOrigin, SessionStore};
    use tokio_util::sync::CancellationToken;

    use super::super::super::{
        AttachHolder, Server, SessionConfigParams,
        bot_sessions::{
            bot_permission_tests::{
                assert_refused_naming_both, codex_handshake_steps, codex_turn_done,
                codex_turn_start, install_fake_agy, install_fake_codex_script, open_live_with_mode,
                write_test_home,
            },
            find_session_file_sync, fold_snapshot_events,
        },
        bot_worktrees::bot_permission_tests::inner::{
            assert_runtime_wire_mode, init_repo_and_project, install_fake_codex, read_worker_mode,
        },
        orchestration::tests::{
            Mcp, codex_env, create_bot, lease_mcp, new_store, seed, write_ndjson,
        },
        wait_projection,
        worktree_tests::init_repo,
    };
    use super::super::*;
    use super::{ApprovalDecision, EventKind, Path, Value, json, started_items};

    fn server_with_bin(home: &Path, bin: &Path) -> Arc<Server> {
        let p = std::env::join_paths([bin, Path::new("/usr/bin"), Path::new("/bin")]).unwrap();
        let reg = Arc::new(tiechui_runtime::Registry::builtin(
            tiechui_runtime::Launch { path: Some(p) },
        ));
        Server::with_runtimes(home.to_path_buf(), reg)
    }

    fn ord_origin(id: &str) -> SessionOrigin {
        SessionOrigin {
            session_id: id.into(),
            bot_id: None,
        }
    }

    fn find_path(home: &Path, sid: &str) -> PathBuf {
        find_session_file_sync(home, sid, &CancellationToken::new()).unwrap()
    }

    fn live_started(live: &Live) -> Vec<SessionStarted> {
        fold_snapshot_events(&lock(&live.projection).snapshot())
            .turns
            .iter()
            .flat_map(|t| started_items(&t.items))
            .collect()
    }

    async fn start_ok(mcp: &Mcp<'_>, args: Value) -> Value {
        mcp.ok("session_start", args).await.1
    }

    async fn start_err(mcp: &Mcp<'_>, args: Value) -> String {
        mcp.err("session_start", args).await
    }

    async fn start_id(mcp: &Mcp<'_>, args: Value) -> ThreadId {
        ThreadId(
            start_ok(mcp, args).await["session_id"]
                .as_str()
                .unwrap()
                .into(),
        )
    }

    fn sync_projects(home: &Path, items: Value) {
        let synced: Vec<BotProjectEntry> = serde_json::from_value(items).unwrap();
        tiechui_workspace::sync_bot_projects(home, &synced, &BTreeMap::new()).unwrap();
    }

    async fn wait_turns(live: &Live, n: usize, st: LiveState) {
        wait_projection(live, |p| {
            p.core().completed_turns().len() == n && p.state() == st
        })
        .await
        .unwrap();
    }

    async fn allow_next_approval(server: &Server, tid: &ThreadId, live: &Live) {
        wait_projection(live, |p| p.has_pending_approval())
            .await
            .unwrap();
        let snap = lock(&live.projection).core().snapshot();
        let aid = snap
            .iter()
            .find_map(|e| match &e.event {
                EventKind::ApprovalRequested { approval_id, .. } => Some(approval_id.clone()),
                _ => None,
            })
            .unwrap();
        let op = Op::ApprovalResponse {
            approval_id: aid,
            turn_id: None,
            decision: ApprovalDecision::AllowOnce,
        };
        server.submit(tid, op).await.unwrap();
    }

    async fn open_with_origin(
        s: &Arc<Server>,
        rt: Option<&str>,
        cwd: PathBuf,
        mode: &str,
        orig: SessionOrigin,
    ) -> (ThreadId, Arc<Live>) {
        let cfg = SessionConfigParams {
            model: rt.is_none().then(|| "alpha/m1".into()),
            mode: Some(mode.into()),
            ..Default::default()
        };
        let (tid, live) = s
            .start_new(rt, cwd, cfg, false, Some(orig), AttachHolder::Headless)
            .await
            .unwrap();
        wait_projection(&live, |p| {
            p.extension_data(PERMISSION_MODE_EVENT)
                .and_then(Value::as_str)
                == Some(mode)
        })
        .await
        .unwrap();
        (tid, live)
    }

    async fn send_ok(mcp: &Mcp<'_>, sid: &str, msg: &str, interrupt: bool) -> Value {
        let mut a = json!({"session_id": sid, "message": msg});
        if interrupt {
            a["interrupt"] = json!(true);
        }
        mcp.ok("session_send", a).await.1
    }

    async fn send_err(mcp: &Mcp<'_>, sid: &str, msg: &str) -> String {
        mcp.err("session_send", json!({"session_id": sid, "message": msg}))
            .await
    }

    struct PermEnv {
        _dir: tempfile::TempDir,
        home: PathBuf,
        proj: PathBuf,
        claude_log: PathBuf,
        codex_log: PathBuf,
        agy_log: PathBuf,
        server: Arc<Server>,
    }

    fn setup_perm_env() -> PermEnv {
        let dir = tempfile::tempdir().unwrap();
        let (home, proj, bin) = (
            dir.path().join("home"),
            dir.path().join("bot-repo"),
            dir.path().join("bin"),
        );
        fs::create_dir_all(&bin).unwrap();
        write_test_home(&home, Some("yolo"));
        init_repo_and_project(&home, &proj);
        let (launch, claude_log) = crate::trust::mock_claude::install(&bin);
        let codex_log = install_fake_codex(dir.path(), &bin);
        let agy_log = install_fake_agy(dir.path(), &bin);
        let reg = Arc::new(tiechui_runtime::Registry::builtin(launch));
        let server = Server::with_runtimes(home.clone(), reg);
        PermEnv {
            _dir: dir,
            home,
            proj,
            claude_log,
            codex_log,
            agy_log,
            server,
        }
    }

    struct ModeRow<'a>(Option<&'a str>, bool, &'a str, &'a str, &'a str, &'a str);

    async fn run_mode_row(env: &PermEnv, bot_path: &Path, r: &ModeRow<'_>) {
        let ModeRow(crt, is_bot, host_m, caller_m, trt, want) = *r;
        write_test_home(&env.home, Some(host_m));
        let cwd = if is_bot { bot_path } else { &env.proj };
        let (caller, _) = open_live_with_mode(&env.server, crt, cwd.to_path_buf(), caller_m).await;
        let (mcp, _l) = lease_mcp(&env.server, &caller.0, cwd);
        let mut args = json!({"prompt": format!("p {trt}"), "runtime": trt, "worktree": false});
        if is_bot {
            args["project"] = json!("bot-repo");
        }
        let wid = start_id(&mcp, args).await;
        let actual = read_worker_mode(&env.server, &wid).await;
        assert_eq!(actual, want, "{crt:?}->{trt}");
        assert_runtime_wire_mode(trt, want, &env.claude_log, &env.codex_log, &env.agy_log);
        let path = find_path(&env.home, &wid.0);
        let st = SessionStore::open_read_only(&path, &CancellationToken::new()).unwrap();
        assert_eq!(tiechui_session::stored_permission_mode(&st), Some(want));
        env.server.force_close(&wid).await;
        env.server.force_close(&caller).await;
    }

    #[tokio::test]
    async fn session_permission_start_and_send_table() {
        let env = setup_perm_env();
        let bot = create_bot(&env.server, "PermBot");
        let rows = [
            ModeRow(None, false, "rules", "yolo", DEFAULT_RUNTIME, "yolo"),
            ModeRow(None, false, "yolo", "rules", "codex", "rules"),
            ModeRow(Some("codex"), false, "rules", "yolo", "codex", "yolo"),
            ModeRow(Some("codex"), false, "yolo", "auto", "claude", "auto"),
            ModeRow(Some("claude"), false, "rules", "yolo", "claude", "yolo"),
            ModeRow(Some("claude"), false, "yolo", "rules", "agy", "rules"),
            ModeRow(Some("agy"), false, "rules", "yolo", "agy", "yolo"),
            ModeRow(Some("agy"), false, "yolo", "auto", DEFAULT_RUNTIME, "auto"),
            ModeRow(None, true, "yolo", "rules", DEFAULT_RUNTIME, "rules"),
            ModeRow(None, true, "rules", "yolo", "codex", "rules"),
            ModeRow(None, true, "yolo", "yolo", "claude", "yolo"),
            ModeRow(None, true, "auto", "yolo", "agy", "auto"),
        ];
        for row in &rows {
            run_mode_row(&env, &bot.path, row).await;
        }
        assert_send_ceiling_cases(&env, &bot.path).await;
        env.server.shutdown_all().await;
    }

    async fn assert_send_ceiling_cases(env: &PermEnv, bp: &Path) {
        write_test_home(&env.home, Some("yolo"));
        let s = &env.server;
        let (ord_r, _) = open_live_with_mode(s, None, env.proj.clone(), "rules").await;
        let (bot_r, _) = open_live_with_mode(s, None, bp.to_path_buf(), "rules").await;
        let (bot_y, _) = open_live_with_mode(s, None, bp.to_path_buf(), "yolo").await;
        let (ord_mcp, _l1) = lease_mcp(s, &ord_r.0, &env.proj);
        let (bot_r_mcp, _l2) = lease_mcp(s, &bot_r.0, bp);
        let (bot_y_mcp, _l3) = lease_mcp(s, &bot_y.0, bp);
        let orig = ord_origin(&ord_r.0);
        let (cy, _) =
            open_with_origin(s, Some("agy"), env.proj.clone(), "yolo", orig.clone()).await;
        s.force_close(&cy).await;
        let (oy, ol) = open_with_origin(s, None, env.proj.clone(), "yolo", orig).await;
        let c = CancellationToken::new();
        let mk = |rt| {
            let st = SessionStore::create_for_runtime(&env.home, &env.proj, rt, false, None, &c);
            ThreadId(st.unwrap().header().id.clone())
        };
        let (def_nat, def_ext) = (mk(None), mk(Some("agy")));
        for (mcp, target, closed) in [
            (&ord_mcp, &cy, true),
            (&ord_mcp, &oy, false),
            (&bot_r_mcp, &cy, true),
            (&bot_r_mcp, &def_nat, true),
        ] {
            let err = send_err(mcp, &target.0, "up").await;
            assert_refused_naming_both(&err, "rules", "yolo");
            if closed {
                assert!(s.live(target).is_err(), "closed target must stay closed");
            }
        }
        assert!(
            fold_snapshot_events(&lock(&ol.projection).snapshot())
                .turns
                .is_empty()
        );
        let r1 = send_ok(&bot_r_mcp, &def_ext.0, "ok", false).await;
        let r2 = send_ok(&bot_y_mcp, &cy.0, "same", false).await;
        assert_eq!(r1["delivered"], json!("sent"));
        assert_eq!(r2["delivered"], json!("sent"));
    }

    fn codex_delivery_steps(thread: &str, prefix: &str) -> Vec<Value> {
        let mut s = codex_handshake_steps(thread);
        let m = |txt: &str| format!("{prefix}\n{txt}");
        let steer = |turn: &str, txt: &str| {
            json!({"expect": {"method": "turn/steer", "params": {
                "threadId": thread, "expectedTurnId": turn,
                "input": [{"type": "text", "text": m(txt)}]
            }}})
        };
        s.extend(codex_turn_start(thread, &m("first-idle"), "t1"));
        s.extend([
            steer("t1", "steer-ok"),
            json!({"emit": {"id": "$id", "result": {"turnId": "t1"}}}),
            steer("t1", "steer-refuse"),
            json!({"emit": {"id": "$id", "error": {"code": -32600, "message": "not steerable"}}}),
            codex_turn_done(thread, "t1"),
        ]);
        s.extend(codex_turn_start(thread, &m("steer-refuse"), "t2"));
        let mut slow = steer("t2", "steer-slow");
        slow["save_id"] = json!("slow");
        s.extend([
            slow,
            json!({"emit": {"id": 11, "method": "item/commandExecution/requestApproval",
                            "params": {"threadId": thread, "turnId": "t2", "itemId": "c11", "command": "echo hold"}}}),
            json!({"expect": {"id": 11, "result": {"decision": "accept"}}}),
            json!({"emit": {"id": "$slow", "error": {"code": -32600, "message": "late refuse"}}}),
            codex_turn_done(thread, "t2"),
        ]);
        s.extend(codex_turn_start(thread, &m("steer-slow"), "t3"));
        s.extend([
            json!({"expect": {"method": "turn/interrupt"}}),
            json!({"emit": {"id": "$id", "result": {}}}),
            json!({"emit": {"method": "turn/completed", "params": {"threadId": thread, "turn": {"id": "t3", "items": [], "status": "interrupted"}}}}),
        ]);
        s.extend(codex_turn_start(thread, &m("urgent-now"), "t4"));
        s.push(codex_turn_done(thread, "t4"));
        s
    }

    #[tokio::test]
    async fn session_delivery_through_session_send_tool() {
        let Some(home) = super::super::super::tests::isolated_home_child_with(
            "TC_SESSION_DISPATCH_DELIVERY",
            "app_server::orchestration_dispatch::tests::unix_dispatch_tests::session_delivery_through_session_send_tool",
            |cmd, _| {
                cmd.env("CHUI_SESSION_STEER_WAIT_MS", "150");
            },
        ) else {
            return;
        };
        let root = home.parent().unwrap();
        let (proj, bin) = (root.join("proj"), root.join("bin"));
        fs::create_dir_all(&proj).unwrap();
        fs::create_dir_all(&bin).unwrap();
        write_test_home(&home, Some("rules"));
        let long_title = format!("Line one\nLine two\t{}", "a".repeat(200));
        let short = compact_preview(&long_title).unwrap();
        assert!(!short.contains('\n') && short.ends_with("..."));
        let prefix = format!("[来自会话「{short}」]");
        let _c = install_fake_codex_script(root, &bin, &codex_delivery_steps("thr-deliv", &prefix));
        let _a = install_fake_agy(root, &bin);
        let agy_sc = r#"{"cliVersion":"1.5.14","turns":[{"steps":[{"sleepMs":200},{"notify":{"params":{"update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"agy-1"}}}}}]},{"steps":[{"notify":{"params":{"update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"agy-2"}}}}}]}]}"#;
        fs::write(root.join("agy-scenario.json"), agy_sc).unwrap();

        let server = server_with_bin(&home, &bin);
        let (caller, clive) = open_live_with_mode(&server, None, proj.clone(), "rules").await;
        tiechui_session::update_meta(&clive.path, |m| m.title = Some(long_title)).unwrap();
        let (mcp, _l) = lease_mcp(&server, &caller.0, &proj);
        let orig = ord_origin(&caller.0);
        let (ctid, cl) =
            open_with_origin(&server, Some("codex"), proj.clone(), "rules", orig.clone()).await;
        assert_codex_send_outcomes(&server, &mcp, &ctid, &cl).await;
        assert_closed_auto_close_and_agy_queue(&server, &mcp, &proj, &orig, &prefix).await;
        server.shutdown_all().await;
    }

    async fn assert_codex_send_outcomes(s: &Server, mcp: &Mcp<'_>, tid: &ThreadId, live: &Live) {
        let id = &tid.0;
        let sent = send_ok(mcp, id, "first-idle", false).await;
        assert_eq!(sent, json!({"session_id": id, "delivered": "sent"}));
        wait_projection(live, |p| p.state() == LiveState::Running)
            .await
            .unwrap();
        let st = send_ok(mcp, id, "steer-ok", false).await;
        assert_eq!(st, json!({"session_id": id, "delivered": "steered"}));
        let q = send_ok(mcp, id, "steer-refuse", false).await;
        assert_eq!(q, json!({"session_id": id, "delivered": "queued"}));
        wait_turns(live, 1, LiveState::Running).await;
        let pend = send_ok(mcp, id, "steer-slow", false).await;
        assert_eq!(
            pend,
            json!({"session_id": id, "delivered": "steered", "pending": true})
        );
        allow_next_approval(s, tid, live).await;
        wait_turns(live, 2, LiveState::Running).await;
        let intr = send_ok(mcp, id, "urgent-now", true).await;
        assert_eq!(intr, json!({"session_id": id, "delivered": "interrupted"}));
        wait_turns(live, 4, LiveState::Idle).await;
        s.submit(tid, Op::SetQueuePaused { paused: true })
            .await
            .unwrap();
        let pq = send_ok(mcp, id, "held-paused", false).await;
        assert_eq!(pq, json!({"session_id": id, "delivered": "queued"}));
    }

    async fn wait_until(mut cond: impl FnMut() -> bool, msg: &str) {
        tokio::time::timeout(Duration::from_secs(5), async {
            while !cond() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect(msg);
    }

    async fn wait_closed(server: &Server, tid: &ThreadId) {
        wait_until(
            || server.live(tid).is_err(),
            "closed target opened for session_send must auto-close once idle",
        )
        .await;
    }

    async fn assert_closed_auto_close_and_agy_queue(
        s: &Arc<Server>,
        mcp: &Mcp<'_>,
        proj: &Path,
        orig: &SessionOrigin,
        prefix: &str,
    ) {
        let (at, _) =
            open_with_origin(s, Some("agy"), proj.to_path_buf(), "rules", orig.clone()).await;
        s.force_close(&at).await;
        let r1 = send_ok(mcp, &at.0, "wake-closed", false).await;
        let r2 = send_ok(mcp, &at.0, "queue-behind", false).await;
        assert_eq!(r1["delivered"], json!("sent"));
        assert_eq!(r2["delivered"], json!("queued"));
        wait_closed(s, &at).await;
        let (_, read) = mcp.read(&at.0).await;
        assert_eq!(read["state"], json!("closed"));
        let u0 = format!("{prefix}\nwake-closed");
        let u1 = format!("{prefix}\nqueue-behind");
        assert_eq!(
            (&read["turns"][0]["user"], &read["turns"][1]["user"]),
            (&json!(u0), &json!(u1))
        );

        let bot = create_bot(s, "SenderBot");
        let (bt, _) = open_live_with_mode(s, None, bot.path.clone(), "rules").await;
        let (bm, _bl) = lease_mcp(s, &bt.0, &bot.path);
        let rb = send_ok(&bm, &at.0, "from-bot", false).await;
        assert_eq!(rb["delivered"], json!("sent"));
        wait_closed(s, &at).await;
        let (_, after) = bm.read(&at.0).await;
        let last = after["turns"].as_array().unwrap().last().unwrap();
        assert_eq!(last["user"], json!("[来自 Bot SenderBot]\nfrom-bot"));
    }

    #[tokio::test]
    async fn session_dispatch_origin_defaults_worktree_title_and_authority() {
        let mut steps = codex_handshake_steps("thr-defaults");
        steps.extend(codex_turn_start("thr-defaults", "switch-rt", "t1"));
        steps.push(codex_turn_done("thr-defaults", "t1"));
        let (dir, home, proj_a, _bin, server) = codex_env(&steps, true);
        let plain = dir.path().join("plain-dir");
        fs::create_dir_all(&plain).unwrap();
        let providers = "[alpha]\nwire = \"openai-completions\"\nbase_url = \"http://127.0.0.1:9\"\napi_key = \"sk-test\"\n\
                         models = [{ id = \"m1\", context_window = 128000, max_output = 4096 }, \
                                   { id = \"m2\", context_window = 128000, max_output = 4096, reasoning = true }]\n";
        fs::write(home.join("providers.toml"), providers).unwrap();
        sync_projects(
            &home,
            json!([{"id": "a", "name": "ProjA", "path": proj_a}, {"id": "p", "name": "Plain", "path": plain}]),
        );
        let cwt =
            tiechui_workspace::create_worktree_with_env(&home, &proj_a, None, &BTreeMap::new())
                .unwrap();
        let wtp = PathBuf::from(&cwt.path);
        let cfg = SessionConfigParams {
            model: Some("alpha/m2".into()),
            thinking: Some(ThinkingLevel::High),
            mode: Some("rules".into()),
            ..Default::default()
        };
        let (ot, ol) = server
            .start_new(None, wtp.clone(), cfg, false, None, AttachHolder::Headless)
            .await
            .unwrap();
        wait_projection(&ol, |p| p.core().thinking() == Some(ThinkingLevel::High))
            .await
            .unwrap();
        let (om, _l1) = lease_mcp(&server, &ot.0, &wtp);

        let sd = start_ok(&om, json!({"prompt": "inherit", "title": "Pinned"})).await;
        assert_eq!(sd["project"], json!("ProjA"));
        let scwd = canonical_key(Path::new(sd["cwd"].as_str().unwrap()));
        assert_eq!(scwd, canonical_key(&proj_a));
        assert_eq!(
            (&sd["runtime"], &sd["model"], &sd["title"]),
            (&json!("chui"), &json!("alpha/m2"), &json!("Pinned"))
        );
        assert!(sd.get("branch").is_none());
        let cp = find_path(&home, sd["session_id"].as_str().unwrap());
        assert_eq!(
            tiechui_session::read_header(&cp).unwrap().origin,
            Some(ord_origin(&ot.0))
        );
        assert_eq!(
            tiechui_session::meta(&cp).unwrap().title.as_deref(),
            Some("Pinned")
        );

        let swt = start_ok(
            &om,
            json!({"prompt": "wt", "worktree": true, "base_branch": "release/v1"}),
        )
        .await;
        let wt =
            tiechui_workspace::session_worktree(&home, Path::new(swt["cwd"].as_str().unwrap()))
                .unwrap();
        assert_eq!((wt.owner_bot_id, wt.coordinator_session_id), (None, None));
        assert_eq!(
            (&*wt.base_branch, swt["branch"].as_str()),
            ("release/v1", Some(&*wt.branch))
        );

        let ssw = start_ok(&om, json!({"prompt": "switch-rt", "runtime": "codex"})).await;
        assert_eq!(
            (&ssw["runtime"], &ssw["model"]),
            (&json!("codex"), &json!("gpt-fake"))
        );

        assert_runtime_options_inheritance(dir.path(), &server, &proj_a).await;
        assert_bot_and_validation_cases(&server, &home, &om, &ot, &proj_a, &plain).await;
        server.shutdown_all().await;
    }

    async fn assert_runtime_options_inheritance(dir: &Path, server: &Arc<Server>, proj: &Path) {
        let mut steps = codex_handshake_steps("thr-opts");
        steps[6] = serde_json::from_str(
            r#"{"emit":{"id":"$id","result":{"data":[{"id":"gpt-fake","model":"gpt-fake","displayName":"GPT-FAKE","description":"","hidden":false,"isDefault":true,"defaultReasoningEffort":"medium","supportedReasoningEfforts":[{"reasoningEffort":"medium","description":"m"},{"reasoningEffort":"high","description":"h"}],"serviceTiers":[{"id":"fast","name":"Fast"}],"defaultServiceTier":"fast"}],"nextCursor":null}}}"#,
        )
        .unwrap();
        steps.extend(codex_turn_start("thr-opts", "same", "t-o1"));
        steps.push(codex_turn_done("thr-opts", "t-o1"));
        write_ndjson(&dir.join("codex.ndjson"), &steps);

        let opts = RuntimeOptions {
            effort: Some("high".into()),
            service_tier: Some("fast".into()),
        };
        let cfg = SessionConfigParams {
            runtime_options: Some(opts.clone()),
            mode: Some("rules".into()),
            ..Default::default()
        };
        let (ct, cl) = server
            .start_new(
                Some("codex"),
                proj.to_path_buf(),
                cfg,
                false,
                None,
                AttachHolder::Headless,
            )
            .await
            .unwrap();
        wait_projection(&cl, |p| p.runtime_options() == Some(&opts))
            .await
            .unwrap();
        let (cm, _l) = lease_mcp(server, &ct.0, proj);
        let same = start_ok(&cm, json!({"prompt": "same"})).await;
        let stid = ThreadId(same["session_id"].as_str().unwrap().into());
        let sp = find_path(&server.home, &stid.0);
        let st = SessionStore::open_read_only(&sp, &CancellationToken::new()).unwrap();
        assert_eq!(same["runtime"], json!("codex"));
        assert_eq!(same["model"], json!("gpt-fake"));
        let has_high = st
            .entries()
            .iter()
            .any(|e| serde_json::to_string(e).unwrap().contains("\"high\""));
        assert!(has_high);

        let tc = start_ok(&cm, json!({"prompt": "to chui", "runtime": "chui"})).await;
        assert_eq!(tc["runtime"], json!("chui"));
        assert_eq!(tc["model"], json!("alpha/m1"));
        let blank = start_err(
            &cm,
            json!({"prompt": "blank", "runtime_options": {"effort": " "}}),
        )
        .await;
        assert!(blank.contains("does not support effort"), "{blank}");
        server.force_close(&stid).await;
        server.force_close(&ct).await;
    }

    async fn assert_bot_and_validation_cases(
        s: &Arc<Server>,
        home: &Path,
        om: &Mcp<'_>,
        ot: &ThreadId,
        proj_a: &Path,
        plain: &Path,
    ) {
        let e1 = start_err(om, json!({"prompt": "x", "base_branch": "main"})).await;
        let e2 = start_err(
            om,
            json!({"prompt": "x", "project": "Plain", "worktree": true}),
        )
        .await;
        assert!(e1.contains("worktree") && e2.contains("Git"), "{e1} | {e2}");
        let eo = start_ok(om, json!({"prompt": "empty opts", "runtime_options": {}})).await;
        assert_eq!(eo["runtime"], json!("chui"));

        let bot = create_bot(s, "DefaultsBot");
        let (bt, _) = open_live_with_mode(s, None, bot.path.clone(), "rules").await;
        let (bm, _lb) = lease_mcp(s, &bt.0, &bot.path);
        let e3 = start_err(&bm, json!({"prompt": "need project"})).await;
        assert!(e3.contains("project"), "{e3}");

        let bwt = start_ok(&bm, json!({"prompt": "bot wt", "project": "ProjA"})).await;
        let bi = tiechui_workspace::session_worktree(home, Path::new(bwt["cwd"].as_str().unwrap()))
            .unwrap();
        assert_eq!(bi.owner_bot_id.as_deref(), Some(&*bot.id));
        assert_eq!(bi.coordinator_session_id, Some(bt.clone()));
        let bp = find_path(home, bwt["session_id"].as_str().unwrap());
        let want_orig = SessionOrigin {
            session_id: bt.0.clone(),
            bot_id: Some(bot.id.clone()),
        };
        assert_eq!(
            tiechui_session::read_header(&bp).unwrap().origin,
            Some(want_orig)
        );

        let bpl = start_ok(
            &bm,
            json!({"prompt": "no wt", "project": plain, "worktree": false}),
        )
        .await;
        assert!(bpl.get("branch").is_none());

        let (fid, _, _) = seed(home, proj_a, None, "foreign", "ok");
        let (aid, ap, _) = seed(home, proj_a, Some((&ot.0, None)), "arch", "ok");
        tiechui_session::update_meta(&ap, |m| m.archived_at = Some(100)).unwrap();
        for (target, needle) in [
            (&ot.0, "current session"),
            (&fid, "not dispatched"),
            (&aid, "archived"),
        ] {
            assert!(send_err(om, target, "no").await.contains(needle));
        }
        assert!(s.live(&ThreadId(fid)).is_err() && s.live(&ThreadId(aid.clone())).is_err());
        s.force_close(ot).await;
        let cs = start_err(om, json!({"prompt": "closed"})).await;
        let cm = send_err(om, &aid, "closed").await;
        assert!(
            cs.contains("not open") && cm.contains("not open"),
            "{cs} | {cm}"
        );
    }

    #[tokio::test]
    async fn session_dispatch_limit_parallel_and_send_wakeup() {
        let Some(home) = super::super::super::tests::isolated_home_child_with(
            "TC_SESSION_DISPATCH_LIMIT",
            "app_server::orchestration_dispatch::tests::unix_dispatch_tests::session_dispatch_limit_parallel_and_send_wakeup",
            |cmd, home| {
                let script = home.parent().unwrap().join("fake-limit.json");
                let body = r#"{"turns":[{"steps":[{"op":"approval","tool":"bash","values":["wait"]},{"op":"hang"}]},{"steps":[{"op":"hang"}]}]}"#;
                fs::write(&script, body).unwrap();
                cmd.env(tiechui_runtime::fake::SCRIPT_ENV, &script);
            },
        ) else {
            return;
        };
        let proj = home.parent().unwrap().join("proj");
        fs::create_dir_all(&proj).unwrap();
        write_test_home(&home, Some("rules"));
        sync_projects(&home, json!([{"id": "p", "name": "Proj", "path": proj}]));

        let server = Server::new(home.clone());
        let bot = create_bot(&server, "LimitBot");
        let (caller, _) = open_live_with_mode(&server, None, bot.path.clone(), "rules").await;
        let (mcp, _l) = lease_mcp(&server, &caller.0, &bot.path);

        let mut active = Vec::new();
        for i in 0..7 {
            let a = json!({"prompt": format!("slot-{i}"), "project": "Proj", "worktree": false, "runtime": "fake"});
            let tid = start_id(&mcp, a).await;
            let live = server.live(&tid).unwrap();
            wait_projection(&live, |p| {
                matches!(p.state(), LiveState::Running | LiveState::Waiting)
            })
            .await
            .unwrap();
            active.push(tid);
        }
        allow_next_approval(&server, &active[0], &server.live(&active[0]).unwrap()).await;

        let race: Vec<_> = (0..4)
            .map(|i| mcp.call("session_start", json!({"prompt": format!("r-{i}"), "project": "Proj", "worktree": false, "runtime": "fake"})))
            .collect();
        let outcomes = futures::future::join_all(race).await;
        assert_eq!(
            outcomes.iter().filter(|r| r.is_ok()).count(),
            1,
            "{outcomes:?}"
        );
        let errs: Vec<&String> = outcomes.iter().filter_map(|r| r.as_ref().err()).collect();
        assert_eq!(errs.len(), 3);
        assert!(errs.iter().all(|e| e.contains('8')), "{errs:?}");

        let (idle, _, _) = seed(&home, &proj, Some((&caller.0, Some(&bot.id))), "old", "ok");
        assert!(send_err(&mcp, &idle, "wake 9th").await.contains('8'));
        assert!(server.live(&ThreadId(idle)).is_err());
        let follow = send_ok(&mcp, &active[0].0, "followup", false).await;
        assert_eq!(follow["session_id"], json!(&active[0].0));
        let fid = new_store(&home, &proj, None).header().id.clone();
        let bot_res = send_ok(&mcp, &fid, "bot ok", false).await;
        assert_eq!(bot_res["delivered"], json!("sent"));
        server.shutdown_all().await;
    }

    fn write_reject_hook(home: &Path, cmd: &str) {
        let hook =
            json!({"hooks":{"UserPromptSubmit":[{"hooks":[{"type":"command","command":cmd}]}]}});
        fs::write(home.join("hooks.json"), hook.to_string()).unwrap();
    }

    async fn assert_rollback_clean(s: &Server, home: &Path, proj: &Path, cl: &Live, mcp: &Mcp<'_>) {
        let wts = tiechui_workspace::list_worktrees_with_env(home, Some(proj), &Default::default())
            .unwrap();
        let (_, listed) = mcp
            .ok("session_list", json!({"dispatched_only": true}))
            .await;
        assert!(wts.is_empty() && listed["sessions"].as_array().unwrap().is_empty());
        assert!(live_started(cl).is_empty() && lock(&s.sessions).len() == 1);
        assert!(lock(&s.orchestration.limiter.reserved).is_empty());
        let out = std::process::Command::new("git")
            .current_dir(proj)
            .args(["worktree", "list", "--porcelain"])
            .output()
            .unwrap();
        let count = String::from_utf8_lossy(&out.stdout)
            .matches("worktree ")
            .count();
        assert!(count == 1 && !proj.join(".tiechui/worktrees").exists());
    }

    #[tokio::test]
    async fn session_dispatch_rollback_on_rejected_first_message() {
        let dir = tempfile::tempdir().unwrap();
        let (home, proj) = (dir.path().join("home"), dir.path().join("proj"));
        init_repo(&proj);
        write_test_home(&home, Some("rules"));
        write_reject_hook(&home, "echo 'first message rejected by hook' >&2; exit 2");

        let server = Server::new(home.clone());
        let (caller, clive) = open_live_with_mode(&server, None, proj.clone(), "rules").await;
        let (mcp, _l) = lease_mcp(&server, &caller.0, &proj);
        let err = start_err(
            &mcp,
            json!({"prompt": "blocked", "worktree": true, "title": "Should Rollback"}),
        )
        .await;
        assert!(err.contains("first message rejected by hook"), "{err}");
        assert_rollback_clean(&server, &home, &proj, &clive, &mcp).await;

        let (marker, release) = (dir.path().join("started"), dir.path().join("release"));
        let cmd = format!(
            "touch '{}'; i=0; while [ ! -f '{}' ] && [ $i -lt 250 ]; do sleep 0.02; i=$((i+1)); done; echo 'aborted reject' >&2; exit 2",
            marker.display(),
            release.display()
        );
        write_reject_hook(&home, &cmd);
        let req = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
                         "params": {"name": "session_start", "arguments": {"prompt": "abort", "worktree": true}}});
        let (hub, tok) = (Arc::clone(&server.builtin_mcp), mcp.token().to_owned());
        let task = tokio::spawn(async move {
            super::super::super::builtin_mcp::tests::mcp_dispatch(&hub, Some(&tok), req).await
        });
        wait_until(|| marker.exists(), "hook should run while active").await;
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        fs::write(&release, "").unwrap();
        wait_until(
            || lock(&server.orchestration.limiter.reserved).is_empty(),
            "rollback after abort",
        )
        .await;
        assert_rollback_clean(&server, &home, &proj, &clive, &mcp).await;
        server.shutdown_all().await;
    }

    #[tokio::test]
    async fn session_dispatch_started_item_external_live_and_reopen() {
        let mut steps = codex_handshake_steps("thr-ext-caller");
        steps.extend(codex_turn_start("thr-ext-caller", "go dispatch", "t-ext-1"));
        steps.extend([
            json!({"emit": {"id": 9, "method": "item/commandExecution/requestApproval",
                            "params": {"threadId": "thr-ext-caller", "turnId": "t-ext-1", "itemId": "c9", "command": "echo hold"}}}),
            json!({"expect": {"id": 9, "result": {"decision": "accept"}}}),
            codex_turn_done("thr-ext-caller", "t-ext-1"),
        ]);
        let (dir, _home, proj, _bin, server) = codex_env(&steps, true);
        let (ct, cl) = open_live_with_mode(&server, Some("codex"), proj.clone(), "rules").await;
        let cpath = cl.path.clone();
        let op = Op::UserInput {
            content: vec![InputContent::Text {
                text: "go dispatch".into(),
            }],
            delivery: InputDelivery::FollowUp,
            client_id: None,
        };
        server.submit(&ct, op).await.unwrap();
        wait_projection(&cl, |p| p.has_pending_approval())
            .await
            .unwrap();

        let (mcp, _l) = lease_mcp(&server, &ct.0, &proj);
        let args = json!({"prompt": "child work", "title": "External Child", "worktree": true, "runtime": "chui"});
        let (_, started) = mcp.ok("session_start", args).await;
        let cid = started["session_id"].as_str().unwrap().to_owned();
        let branch = started["branch"].as_str().unwrap().to_owned();
        allow_next_approval(&server, &ct, &cl).await;
        wait_projection(&cl, |p| {
            let turns = fold_snapshot_events(&p.snapshot()).turns;
            turns.iter().any(|t| !started_items(&t.items).is_empty())
                && p.state() == LiveState::Idle
        })
        .await
        .unwrap();
        let live = live_started(&cl);
        assert_eq!(live.len(), 1);
        assert_eq!(
            (&*live[0].session_id.0, &*live[0].title, &*live[0].runtime),
            (&*cid, "External Child", "chui")
        );
        assert_eq!(live[0].branch.as_deref(), Some(&*branch));
        assert_eq!(
            canonical_key(Path::new(&live[0].project_path)),
            canonical_key(&proj)
        );

        server.force_close(&ct).await;
        let mut resume = codex_handshake_steps("thr-ext-caller");
        resume[3]["expect"]["method"] = json!("thread/resume");
        write_ndjson(&dir.path().join("codex.ndjson"), &resume);
        let reopened = server.open_existing_headless(cpath).await.unwrap();
        assert_eq!(live_started(&reopened), live);
        server.shutdown_all().await;
    }
}
