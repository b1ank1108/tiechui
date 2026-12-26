#![cfg(all(unix, feature = "workspace", feature = "fake-runtime"))]

use std::fs;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use axum::http::StatusCode;
use serde_json::{Value, json};
use tiechui_model::ToolCall as ModelToolCall;
use tiechui_protocol::app::{BotCreateParams, BotRecord, BotUpdateParams, LiveState};
use tiechui_protocol::{
    ApprovalDecision, ApprovalRequest, BotAccessAction, BotAccessBot, BotAccessScope, EventKind,
    Item, ItemId, KnownItem, NotificationItem, NotificationOutcome, NotificationSource, Op,
    SubagentItem, ThinkingLevel, ThreadId,
};
use tiechui_session::{SessionOrigin, SessionStore};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

use super::super::{
    ClientRequest, Live, ReplaceKeeper, Server, SessionConfigParams,
    bot_sessions::{
        bot_permission_tests::{codex_handshake_steps, codex_turn_done, open_live_with_mode},
        find_session_file_sync,
    },
    bot_worktrees::bot_permission_tests::inner::read_worker_mode,
    builtin_mcp::tests::mcp_dispatch,
    delivery::{
        active_turn_id,
        tests::{
            InMemoryProvider, NativeAction, allow_next_approval, attach_in_memory_native_with,
            submit_follow_up,
        },
    },
    lock,
    orchestration::tests::{
        Mcp, create_bot, grant_bot_project, lease_mcp, lease_mcp_with_origin, write_ndjson,
    },
    orchestration_control::tests::{claude_init, claude_turn},
    orchestration_notices::{
        NoticeRequester, send_tracked,
        tests::{notices_of, wait_until},
    },
    projection::Projection,
};
use super::tests::{
    AccessEnv, ToolOrAckProvider, accept_decision, access_cards, access_notices, live_started,
    seed_closed_session, spawn_held_workers, wait_for,
};
use crate::session_tools::{
    CallerKind, DISPATCHED_REFUSAL, HANDOFF_REFUSAL, HANDOFF_TOOL_NAME, ORDINARY_HANDOFF_REFUSAL,
    SUBAGENT_REFUSAL, SessionAccess, mcp_tool_defs,
};

fn create_bot_with(server: &Server, params: BotCreateParams) -> BotRecord {
    server
        .workspace
        .bots()
        .unwrap()
        .create(&params, Path::new("/usr/bin/true"))
        .unwrap()
}

fn update_bot(server: &Server, params: BotUpdateParams) -> BotRecord {
    server
        .workspace
        .bots()
        .unwrap()
        .update(&params, Path::new("/usr/bin/true"))
        .unwrap()
}

fn bot_ref(bot: &BotRecord) -> BotAccessBot {
    BotAccessBot {
        id: bot.id.clone(),
        name: bot.name.clone(),
    }
}

async fn mcp_tool_names(server: &Server, token: &str) -> Vec<String> {
    let req = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"});
    let (st, resp) = mcp_dispatch(&server.builtin_mcp, Some(token), req).await;
    assert_eq!(st, StatusCode::OK);
    resp["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|t| t["name"].as_str().map(str::to_owned))
        .collect()
}

async fn mcp_call_with_meta(
    server: &Server,
    token: &str,
    name: &str,
    args: Value,
    meta: Value,
) -> (bool, String) {
    let req = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/call",
        "params": {"name": name, "arguments": args, "_meta": meta}
    });
    let (st, resp) = mcp_dispatch(&server.builtin_mcp, Some(token), req).await;
    assert_eq!(st, StatusCode::OK);
    let res = &resp["result"];
    (
        res["isError"].as_bool().unwrap(),
        res["content"][0]["text"].as_str().unwrap().to_owned(),
    )
}

async fn open_handoff_session(
    env: &AccessEnv,
    from_tid: &ThreadId,
    from_bot: &BotRecord,
    to_bot: &BotRecord,
    mode: &str,
) -> (ThreadId, Arc<Live>, SessionOrigin) {
    let origin = SessionOrigin {
        session_id: from_tid.0.clone(),
        bot_id: Some(from_bot.id.clone()),
    };
    let kind = CallerKind::Handoff {
        bot_id: to_bot.id.clone(),
        from_bot_id: from_bot.id.clone(),
    };
    let (tid, live) = env
        .open_native_with_caller(
            &to_bot.path,
            Some(origin.clone()),
            kind,
            ToolOrAckProvider::new(),
            mode,
            true,
        )
        .await;
    (tid, live, origin)
}

async fn run_native_probe(
    env: &AccessEnv,
    cwd: &Path,
    origin: Option<SessionOrigin>,
    kind: CallerKind,
    args: Value,
) -> (Vec<String>, bool, String) {
    let prov = ToolOrAckProvider::new();
    let call_id = format!("hc-{}", tiechui_session::new_id());
    *lock(&prov.pending_call) = Some(ModelToolCall {
        id: call_id.clone(),
        name: HANDOFF_TOOL_NAME.into(),
        arguments: args,
        opaque: None,
    });
    let (tid, live) = env
        .open_native_with_caller(cwd, origin, kind, prov.clone(), "auto", true)
        .await;
    submit_follow_up(&env.server, &tid, "run-tool").await;
    wait_for(&live, |p| {
        !p.core().completed_turns().is_empty() && p.state() == LiveState::Idle
    })
    .await;
    let (is_err, text) = find_tool_result(&lock(&live.projection), &call_id);
    let tools = lock(&prov.seen_tools).clone();
    env.server.force_close(&tid).await;
    (tools, is_err, text)
}

fn find_tool_result(proj: &Projection, cid: &str) -> (bool, String) {
    proj.core()
        .completed_turns()
        .iter()
        .flat_map(|t| &t.items)
        .find_map(|item| match item {
            Item::Known(KnownItem::ToolResult {
                call_id,
                output,
                is_error,
                ..
            }) if call_id.0 == cid => Some((
                *is_error,
                output["content"][0]["text"].as_str().unwrap().to_owned(),
            )),
            _ => None,
        })
        .unwrap()
}

#[test]
fn bot_handoff_refused_tool_defs_under_6kb_and_identity_rules() {
    let bot_defs = mcp_tool_defs(SessionAccess::Bot);
    assert_eq!(bot_defs.len(), 8);
    let bytes = serde_json::to_string(&bot_defs).unwrap().len();
    assert!(bytes <= 6 * 1024, "8 tool defs exceed 6 KB: {bytes} bytes");

    let handoff = bot_defs
        .iter()
        .find(|d| d["name"] == HANDOFF_TOOL_NAME)
        .unwrap();
    assert_eq!(handoff["annotations"]["readOnlyHint"], json!(false));
    assert_eq!(handoff["_meta"]["anthropic/alwaysLoad"], json!(true));

    for (access, count, has_handoff) in [
        (SessionAccess::Bot, 8, true),
        (SessionAccess::Ordinary, 7, false),
        (SessionAccess::Handoff, 7, false),
        (SessionAccess::Dispatched, 2, false),
    ] {
        let defs = mcp_tool_defs(access);
        assert_eq!(defs.len(), count, "{access:?}");
        assert_eq!(
            defs.iter().any(|d| d["name"] == HANDOFF_TOOL_NAME),
            has_handoff,
            "{access:?}"
        );
    }

    let bot_orig = SessionOrigin {
        session_id: "s1".into(),
        bot_id: Some("bot-a".into()),
    };
    let ord_orig = SessionOrigin {
        session_id: "s1".into(),
        bot_id: None,
    };
    assert_eq!(CallerKind::from_identity(None, None), CallerKind::Ordinary);
    assert_eq!(
        CallerKind::from_identity(None, Some("bot-b".into())),
        CallerKind::Bot {
            bot_id: "bot-b".into()
        }
    );
    assert_eq!(
        CallerKind::from_identity(Some(&bot_orig), Some("bot-b".into())),
        CallerKind::Handoff {
            bot_id: "bot-b".into(),
            from_bot_id: "bot-a".into()
        }
    );
    assert_eq!(
        CallerKind::from_identity(Some(&ord_orig), Some("bot-b".into())),
        CallerKind::Dispatched
    );
    assert_eq!(
        CallerKind::from_identity(Some(&bot_orig), None),
        CallerKind::Dispatched
    );
}

#[tokio::test]
async fn bot_handoff_refused_table_mcp_and_targets() {
    let env = AccessEnv::new("auto");
    let bot_a = create_bot(&env.server, "AlphaBot");
    let agents_md = fs::read_to_string(bot_a.path.join("AGENTS.md")).unwrap();
    assert!(
        agents_md.contains(HANDOFF_TOOL_NAME) && agents_md.contains("通知"),
        "{agents_md}"
    );
    let bot_b = create_bot(&env.server, "BetaBot");
    let bot_paused = create_bot(&env.server, "SleepyBot");
    let bot_paused = update_bot(
        &env.server,
        BotUpdateParams {
            bot_id: bot_paused.id.clone(),
            paused: Some(true),
            ..Default::default()
        },
    );
    let dup1 = create_bot(&env.server, "TwinBot");
    let dup2 = create_bot(&env.server, "TwinBotTemp");
    let dup2_json = dup2.path.join("bot.json");
    let mut raw: Value = serde_json::from_slice(&fs::read(&dup2_json).unwrap()).unwrap();
    raw["name"] = json!("TwinBot");
    fs::write(&dup2_json, serde_json::to_vec_pretty(&raw).unwrap()).unwrap();

    let (a_tid, a_live) = open_live_with_mode(&env.server, None, bot_a.path.clone(), "auto").await;
    let (ord_tid, ord_live) =
        open_live_with_mode(&env.server, None, env.proj.clone(), "auto").await;
    env.hold(&a_live);
    env.hold(&ord_live);
    let (handoff_tid, _, handoff_orig) =
        open_handoff_session(&env, &a_tid, &bot_a, &bot_b, "auto").await;

    let (mcp_a, _la) = lease_mcp(&env.server, &a_tid.0, &bot_a.path);
    let (mcp_ord, _lo) = lease_mcp(&env.server, &ord_tid.0, &env.proj);
    let (mcp_ho, _lh) = lease_mcp_with_origin(
        &env.server,
        &handoff_tid.0,
        &bot_b.path,
        Some(&handoff_orig),
    );
    let disp_orig = SessionOrigin {
        session_id: ord_tid.0.clone(),
        bot_id: None,
    };
    let (mcp_disp_proj, _ldp) =
        lease_mcp_with_origin(&env.server, "disp-proj", &env.proj, Some(&disp_orig));
    let (mcp_disp_bot, _ldb) =
        lease_mcp_with_origin(&env.server, "disp-bot", &bot_b.path, Some(&disp_orig));

    assert!(
        mcp_tool_names(&env.server, mcp_a.token())
            .await
            .contains(&HANDOFF_TOOL_NAME.into())
    );
    for tok in [
        mcp_ord.token(),
        mcp_ho.token(),
        mcp_disp_proj.token(),
        mcp_disp_bot.token(),
    ] {
        assert!(
            !mcp_tool_names(&env.server, tok)
                .await
                .contains(&HANDOFF_TOOL_NAME.into())
        );
    }

    let targets_a = mcp_a.ok("session_targets", json!({})).await.1;
    let other_bots = targets_a["bots"].as_array().unwrap();
    assert!(!other_bots.iter().any(|b| b["id"] == bot_a.id));
    assert!(
        other_bots.iter().any(|b| {
            b["id"] == bot_b.id && b["name"] == "BetaBot" && b["paused"] == json!(false)
        })
    );
    assert!(other_bots.iter().any(|b| {
        b["id"] == bot_paused.id && b["name"] == "SleepyBot" && b["paused"] == json!(true)
    }));
    assert!(
        mcp_ord
            .ok("session_targets", json!({}))
            .await
            .1
            .get("bots")
            .is_none()
    );
    assert!(
        mcp_ho
            .ok("session_targets", json!({}))
            .await
            .1
            .get("bots")
            .is_none()
    );

    let bot_target_cases: &[(&str, &str)] = &[
        (&bot_a.name, "same bot"),
        (&bot_a.id, "same bot"),
        (&bot_paused.name, "paused"),
        (&bot_paused.id, "paused"),
        ("NoSuchBot", "not found"),
        (&dup1.name, "ambiguous"),
    ];
    for &(target, needle) in bot_target_cases {
        let err = mcp_a
            .err("handoff_to_bot", json!({"bot": target, "task": "check"}))
            .await;
        assert!(err.contains(needle), "target={target}: {err}");
        assert!(access_cards(&a_live).is_empty(), "target={target}");
    }

    let caller_cases: &[(&Mcp<'_>, &str)] = &[
        (&mcp_ho, HANDOFF_REFUSAL),
        (&mcp_disp_proj, DISPATCHED_REFUSAL),
        (&mcp_disp_bot, DISPATCHED_REFUSAL),
        (&mcp_ord, ORDINARY_HANDOFF_REFUSAL),
    ];
    for &(mcp, want) in caller_cases {
        let err = mcp
            .err(
                "handoff_to_bot",
                json!({"bot": &bot_b.name, "task": "nope"}),
            )
            .await;
        assert_eq!(err, want);
    }

    assert_handoff_dispatch_limit(&env, &a_tid, &bot_a, &bot_b, &mcp_a).await;
    env.server.shutdown_all().await;
}

async fn assert_handoff_dispatch_limit(
    env: &AccessEnv,
    a_tid: &ThreadId,
    bot_a: &BotRecord,
    bot_b: &BotRecord,
    mcp_a: &Mcp<'_>,
) {
    let orig = SessionOrigin {
        session_id: a_tid.0.clone(),
        bot_id: Some(bot_a.id.clone()),
    };
    let (releases, active) = spawn_held_workers(env, &bot_b.path, orig, 8).await;
    let lim_err = mcp_a
        .err(
            "handoff_to_bot",
            json!({"bot": &bot_b.name, "task": "9th slot"}),
        )
        .await;
    assert!(lim_err.contains('8'), "{lim_err}");
    for rel in releases {
        rel.notify_one();
    }
    for tid in active {
        env.server.force_close(&tid).await;
    }
}

#[tokio::test]
async fn bot_handoff_refused_native_visibility_and_calls() {
    let env = AccessEnv::new("auto");
    let bot_a = create_bot(&env.server, "NativeA");
    let bot_b = create_bot(&env.server, "NativeB");
    let bot_p = update_bot(
        &env.server,
        BotUpdateParams {
            bot_id: create_bot(&env.server, "NativePaused").id,
            paused: Some(true),
            ..Default::default()
        },
    );

    let bot_orig = SessionOrigin {
        session_id: "s-a".into(),
        bot_id: Some(bot_a.id.clone()),
    };
    let ord_orig = SessionOrigin {
        session_id: "s-o".into(),
        bot_id: None,
    };

    let cases = [
        (
            bot_a.path.as_path(),
            None,
            CallerKind::Bot {
                bot_id: bot_a.id.clone(),
            },
            json!({"bot": &bot_a.name, "task": "self"}),
            true,
            "same bot",
        ),
        (
            bot_a.path.as_path(),
            None,
            CallerKind::Bot {
                bot_id: bot_a.id.clone(),
            },
            json!({"bot": &bot_p.name, "task": "paused"}),
            true,
            "paused",
        ),
        (
            bot_b.path.as_path(),
            Some(bot_orig),
            CallerKind::Handoff {
                bot_id: bot_b.id.clone(),
                from_bot_id: bot_a.id.clone(),
            },
            json!({"bot": &bot_a.name, "task": "again"}),
            false,
            HANDOFF_REFUSAL,
        ),
        (
            env.proj.as_path(),
            Some(ord_orig),
            CallerKind::Dispatched,
            json!({"bot": &bot_b.name, "task": "disp"}),
            false,
            DISPATCHED_REFUSAL,
        ),
        (
            env.proj.as_path(),
            None,
            CallerKind::Ordinary,
            json!({"bot": &bot_b.name, "task": "ord"}),
            false,
            ORDINARY_HANDOFF_REFUSAL,
        ),
    ];
    for (cwd, orig, kind, args, expect_visible, needle) in cases {
        let (tools, is_err, text) = run_native_probe(&env, cwd, orig, kind, args).await;
        assert_eq!(
            tools.iter().any(|t| t == HANDOFF_TOOL_NAME),
            expect_visible,
            "{needle}: {tools:?}"
        );
        assert!(is_err, "expected error containing '{needle}', got: {text}");
        assert!(text.contains(needle), "expected '{needle}', got: {text}");
    }
    env.server.shutdown_all().await;
}

#[tokio::test]
async fn bot_handoff_refused_subagents_over_mcp() {
    let env = AccessEnv::new("auto");
    let bot_a = create_bot(&env.server, "SubA");
    let bot_b = create_bot(&env.server, "SubB");

    let (codex_tid, codex_live) =
        open_live_with_mode(&env.server, Some("codex"), bot_a.path.clone(), "auto").await;
    env.hold(&codex_live);
    let codex_tok = env.server.builtin_mcp.lease_token(&codex_tid).unwrap();
    let codex_sub = json!({"x-codex-turn-metadata": {
        "session_id": "s-root", "thread_id": "t-sub", "thread_source": "subagent"
    }});
    let (is_err, text) = mcp_call_with_meta(
        &env.server,
        &codex_tok,
        HANDOFF_TOOL_NAME,
        json!({"bot": &bot_b.name, "task": "subagent"}),
        codex_sub,
    )
    .await;
    assert!(is_err);
    assert_eq!(text, SUBAGENT_REFUSAL);

    let (in_n, rel) = (
        Arc::new(tokio::sync::Notify::new()),
        Arc::new(tokio::sync::Notify::new()),
    );
    let hold_prov = super::super::delivery::tests::InMemoryProvider::new(vec![
        super::super::delivery::tests::NativeAction::WaitAndText(in_n.clone(), rel.clone(), "ok"),
    ]);
    let (cl_tid, cl_live) = attach_in_memory_native_with(
        &env.server,
        &env.home,
        &bot_a.path,
        hold_prov,
        None,
        None,
        |_, _| None,
    )
    .await;
    env.hold(&cl_live);
    submit_follow_up(&env.server, &cl_tid, "hold").await;
    in_n.notified().await;
    let turn_id = active_turn_id(lock(&cl_live.projection).core())
        .cloned()
        .unwrap();
    let sub_item = SubagentItem {
        id: ItemId("ag-1:toolu_ho_sub".into()),
        parent_call_id: ItemId("tu-parent".into()),
        agent_id: "ag-1".into(),
        item: KnownItem::ToolCall {
            id: ItemId("ag-1:toolu_ho_sub".into()),
            name: HANDOFF_TOOL_NAME.into(),
            arguments: json!({"bot": &bot_b.name, "task": "sub"}),
        },
    }
    .into_item();
    env.server.emit_synthetic_event(
        &cl_tid,
        EventKind::ItemCompleted {
            turn_id,
            item: sub_item,
        },
    );
    wait_for(&cl_live, |p| {
        p.core()
            .open_turn_events()
            .iter()
            .any(|e| matches!(&e.event, EventKind::ItemCompleted { item, .. } if item.id().is_some_and(|i| i.0 == "ag-1:toolu_ho_sub")))
    })
    .await;
    let (cl_mcp, _l) = lease_mcp(&env.server, &cl_tid.0, &bot_a.path);
    let (is_err, text) = mcp_call_with_meta(
        &env.server,
        cl_mcp.token(),
        HANDOFF_TOOL_NAME,
        json!({"bot": &bot_b.name, "task": "sub"}),
        json!({"claudecode/toolUseId": "toolu_ho_sub"}),
    )
    .await;
    assert!(is_err);
    assert_eq!(text, SUBAGENT_REFUSAL);
    rel.notify_one();
    env.server.shutdown_all().await;
}

#[tokio::test]
async fn bot_handoff_access_both_granted_lower_level_and_targets() {
    let env = AccessEnv::new("yolo");
    let bot_a = create_bot(&env.server, "GrantA");
    let bot_b = create_bot(&env.server, "GrantB");
    grant_bot_project(&env.home, &bot_a.id, &env.proj, "yolo");
    grant_bot_project(&env.home, &bot_b.id, &env.proj, "rules");
    grant_bot_project(&env.home, &bot_a.id, &env.plain, "auto");

    let (a_tid, a_live) = open_live_with_mode(&env.server, None, bot_a.path.clone(), "yolo").await;
    env.hold(&a_live);
    let (ho_tid, ho_live, ho_orig) =
        open_handoff_session(&env, &a_tid, &bot_a, &bot_b, "yolo").await;
    let (mcp, _l) = lease_mcp_with_origin(&env.server, &ho_tid.0, &bot_b.path, Some(&ho_orig));

    let targets = mcp.ok("session_targets", json!({})).await.1;
    assert!(targets.get("bots").is_none());
    let ps = targets["projects"].as_array().unwrap();
    let pa = ps.iter().find(|p| p["name"] == "ProjA").unwrap();
    let pl = ps.iter().find(|p| p["name"] == "Plain").unwrap();
    assert_eq!(pa["access"], json!("rules"));
    assert!(pl.get("access").is_none());

    let started = mcp
        .ok(
            "session_start",
            json!({"project": "ProjA", "prompt": "work", "runtime": "agy", "worktree": false}),
        )
        .await
        .1;
    let wid = ThreadId(started["session_id"].as_str().unwrap().into());
    assert!(access_cards(&ho_live).is_empty());
    assert_eq!(read_worker_mode(&env.server, &wid).await, "rules");
    let wpath = find_session_file_sync(&env.home, &wid.0, &CancellationToken::new()).unwrap();
    assert_eq!(
        tiechui_session::read_header(&wpath).unwrap().origin,
        Some(SessionOrigin {
            session_id: ho_tid.0.clone(),
            bot_id: Some(bot_b.id.clone()),
        })
    );

    let (s_rules, _) =
        seed_closed_session(&env.home, &env.proj, "rules", Some("Proj Rules"), None).await;
    let (s_auto, _) =
        seed_closed_session(&env.home, &env.proj, "auto", Some("Proj Auto"), None).await;
    assert_eq!(
        mcp.ok(
            "session_send",
            json!({"session_id": &s_rules, "message": "ok"})
        )
        .await
        .1["delivered"],
        json!("sent")
    );
    assert!(access_cards(&ho_live).is_empty());

    let wait_send = mcp
        .ok(
            "session_send",
            json!({"session_id": &s_auto, "message": "needs auto"}),
        )
        .await
        .1;
    assert_eq!(wait_send["status"], json!("waiting_for_user"));
    let cards = access_cards(&ho_live);
    assert_eq!(cards.len(), 1);
    assert!(access_cards(&a_live).is_empty());
    assert_eq!(
        cards[0].1,
        ApprovalRequest::BotAccess {
            bots: vec![bot_ref(&bot_b)],
            action: BotAccessAction::Send,
            project: "ProjA".into(),
            project_path: env.proj.display().to_string(),
            subject: "needs auto".into(),
            modes: vec!["auto".into()],
        }
    );
    env.server.shutdown_all().await;
}

#[tokio::test]
async fn bot_handoff_access_one_missing_caps_modes_and_stores_only_missing() {
    let env = AccessEnv::new("yolo");
    let bot_a = create_bot(&env.server, "OneMissA");
    let bot_b = create_bot(&env.server, "OneMissB");
    grant_bot_project(&env.home, &bot_a.id, &env.proj, "auto");
    grant_bot_project(&env.home, &bot_b.id, &env.plain, "rules");

    let (a_tid, a_live) = open_live_with_mode(&env.server, None, bot_a.path.clone(), "yolo").await;
    env.hold(&a_live);
    let (ho_tid, ho_live, ho_orig) =
        open_handoff_session(&env, &a_tid, &bot_a, &bot_b, "yolo").await;
    let (mcp, _l) = lease_mcp_with_origin(&env.server, &ho_tid.0, &bot_b.path, Some(&ho_orig));

    let res = mcp
        .ok(
            "session_start",
            json!({"project": "ProjA", "prompt": "once task", "runtime": "agy", "worktree": false}),
        )
        .await
        .1;
    assert_eq!(res["status"], json!("waiting_for_user"));
    let cards = access_cards(&ho_live);
    assert_eq!(cards.len(), 1);
    assert!(access_cards(&a_live).is_empty());
    assert_eq!(
        cards[0].1,
        ApprovalRequest::BotAccess {
            bots: vec![bot_ref(&bot_b)],
            action: BotAccessAction::Start,
            project: "ProjA".into(),
            project_path: env.proj.display().to_string(),
            subject: "once task".into(),
            modes: vec!["rules".into(), "auto".into()],
        }
    );
    env.submit_answer(
        &ho_tid,
        &cards[0].0,
        accept_decision(BotAccessScope::Once, "auto"),
    )
    .await
    .unwrap();
    wait_until(|| live_started(&ho_live).len() == 1, "once worker").await;
    let s1 = live_started(&ho_live)[0].session_id.0.clone();
    assert_eq!(
        tiechui_workspace::bot_session_grant(&env.home, &bot_b.id, &s1).unwrap(),
        Some("auto".into())
    );
    assert_eq!(
        tiechui_workspace::bot_session_grant(&env.home, &bot_a.id, &s1).unwrap(),
        None
    );
    assert_eq!(
        tiechui_workspace::bot_project_grant(&env.home, &bot_b.id, &env.proj).unwrap(),
        None
    );
    assert_eq!(
        tiechui_workspace::bot_project_grant(&env.home, &bot_a.id, &env.proj).unwrap(),
        Some("auto".into())
    );

    let res2 = mcp
        .ok(
            "session_start",
            json!({"project": "Plain", "prompt": "plain task", "runtime": "agy", "worktree": false}),
        )
        .await
        .1;
    assert_eq!(res2["status"], json!("waiting_for_user"));
    let cards2 = access_cards(&ho_live);
    assert_eq!(cards2.len(), 1);
    assert_eq!(
        cards2[0].1,
        ApprovalRequest::BotAccess {
            bots: vec![bot_ref(&bot_a)],
            action: BotAccessAction::Start,
            project: "Plain".into(),
            project_path: env.plain.display().to_string(),
            subject: "plain task".into(),
            modes: vec!["rules".into()],
        }
    );
    env.submit_answer(
        &ho_tid,
        &cards2[0].0,
        accept_decision(BotAccessScope::Project, "rules"),
    )
    .await
    .unwrap();
    wait_until(|| live_started(&ho_live).len() == 2, "plain worker").await;
    assert_eq!(
        tiechui_workspace::bot_project_grant(&env.home, &bot_a.id, &env.plain).unwrap(),
        Some("rules".into())
    );
    assert_eq!(
        tiechui_workspace::bot_project_grant(&env.home, &bot_b.id, &env.plain).unwrap(),
        Some("rules".into())
    );
    env.server.shutdown_all().await;
}

#[tokio::test]
async fn bot_handoff_access_both_missing_one_card_once_and_project() {
    let env = AccessEnv::new("auto");
    let bot_a = create_bot(&env.server, "BothMissA");
    let bot_b = create_bot(&env.server, "BothMissB");

    let (a_tid, a_live) = open_live_with_mode(&env.server, None, bot_a.path.clone(), "yolo").await;
    env.hold(&a_live);
    let (ho_tid, ho_live, ho_orig) =
        open_handoff_session(&env, &a_tid, &bot_a, &bot_b, "yolo").await;
    let (mcp, _l) = lease_mcp_with_origin(&env.server, &ho_tid.0, &bot_b.path, Some(&ho_orig));

    let res = mcp
        .ok(
            "session_start",
            json!({"project": "ProjA", "prompt": "both once", "runtime": "agy", "worktree": false}),
        )
        .await
        .1;
    assert_eq!(res["status"], json!("waiting_for_user"));
    let cards = access_cards(&ho_live);
    assert_eq!(cards.len(), 1);
    assert_eq!(
        cards[0].1,
        ApprovalRequest::BotAccess {
            bots: vec![bot_ref(&bot_b), bot_ref(&bot_a)],
            action: BotAccessAction::Start,
            project: "ProjA".into(),
            project_path: env.proj.display().to_string(),
            subject: "both once".into(),
            modes: vec!["rules".into(), "auto".into()],
        }
    );
    env.submit_answer(
        &ho_tid,
        &cards[0].0,
        accept_decision(BotAccessScope::Once, "auto"),
    )
    .await
    .unwrap();
    wait_until(|| live_started(&ho_live).len() == 1, "both once worker").await;
    let s1 = live_started(&ho_live)[0].session_id.clone();
    wait_until(|| env.server.live(&s1).is_err(), "s1 closes").await;
    for bid in [&bot_a.id, &bot_b.id] {
        assert_eq!(
            tiechui_workspace::bot_session_grant(&env.home, bid, &s1.0).unwrap(),
            Some("auto".into())
        );
        assert_eq!(
            tiechui_workspace::bot_project_grant(&env.home, bid, &env.proj).unwrap(),
            None
        );
    }

    let follow = mcp
        .ok(
            "session_send",
            json!({"session_id": &s1.0, "message": "follow up"}),
        )
        .await
        .1;
    assert_eq!(follow["delivered"], json!("sent"));
    assert!(access_cards(&ho_live).is_empty());

    let res2 = mcp
        .ok(
            "session_start",
            json!({"project": "Plain", "prompt": "both project", "runtime": "agy", "worktree": false}),
        )
        .await
        .1;
    assert_eq!(res2["status"], json!("waiting_for_user"));
    let cards2 = access_cards(&ho_live);
    assert_eq!(cards2.len(), 1);
    env.submit_answer(
        &ho_tid,
        &cards2[0].0,
        accept_decision(BotAccessScope::Project, "rules"),
    )
    .await
    .unwrap();
    wait_until(
        || access_notices(&ho_live).len() == 2,
        "both project notice",
    )
    .await;
    assert_eq!(
        access_notices(&ho_live)[1].outcome,
        NotificationOutcome::Completed
    );
    for bid in [&bot_a.id, &bot_b.id] {
        assert_eq!(
            tiechui_workspace::bot_project_grant(&env.home, bid, &env.plain).unwrap(),
            Some("rules".into())
        );
    }

    let direct = mcp
        .ok(
            "session_start",
            json!({"project": "Plain", "prompt": "now direct", "runtime": "agy", "worktree": false}),
        )
        .await
        .1;
    assert!(direct["session_id"].as_str().is_some());
    assert!(access_cards(&ho_live).is_empty());

    let (proj_auto, _) =
        seed_closed_session(&env.home, &env.proj, "auto", Some("Proj Auto Two"), None).await;
    let send_wait = mcp
        .ok(
            "session_send",
            json!({"session_id": &proj_auto, "message": "two bot send"}),
        )
        .await
        .1;
    assert_eq!(send_wait["status"], json!("waiting_for_user"));
    let cards3 = access_cards(&ho_live);
    assert_eq!(cards3.len(), 1);
    assert_eq!(
        cards3[0].1,
        ApprovalRequest::BotAccess {
            bots: vec![bot_ref(&bot_b), bot_ref(&bot_a)],
            action: BotAccessAction::Send,
            project: "ProjA".into(),
            project_path: env.proj.display().to_string(),
            subject: "two bot send".into(),
            modes: vec!["auto".into()],
        }
    );
    env.submit_answer(
        &ho_tid,
        &cards3[0].0,
        accept_decision(BotAccessScope::Once, "auto"),
    )
    .await
    .unwrap();
    wait_until(
        || access_notices(&ho_live).len() == 3,
        "two bot send notice",
    )
    .await;
    assert_eq!(
        access_notices(&ho_live)[2].outcome,
        NotificationOutcome::Completed
    );
    for bid in [&bot_a.id, &bot_b.id] {
        assert_eq!(
            tiechui_workspace::bot_session_grant(&env.home, bid, &proj_auto).unwrap(),
            Some("auto".into())
        );
    }
    assert_eq!(
        mcp.ok(
            "session_switch_runtime",
            json!({"session_id": &proj_auto, "runtime": "chui"})
        )
        .await
        .1["runtime"],
        json!("chui")
    );
    assert!(access_cards(&ho_live).is_empty());
    env.server.shutdown_all().await;
}

#[tokio::test]
async fn bot_handoff_access_deleted_sender_and_own_bot_home_refused() {
    let env = AccessEnv::new("auto");
    let bot_a = create_bot(&env.server, "DelA");
    let bot_b = create_bot(&env.server, "DelB");
    grant_bot_project(&env.home, &bot_a.id, &env.proj, "auto");
    grant_bot_project(&env.home, &bot_b.id, &env.proj, "auto");

    let (a_tid, a_live) = open_live_with_mode(&env.server, None, bot_a.path.clone(), "auto").await;
    env.hold(&a_live);
    let (ho_tid, ho_live, ho_orig) =
        open_handoff_session(&env, &a_tid, &bot_a, &bot_b, "auto").await;
    let (mcp_a, _la) = lease_mcp(&env.server, &a_tid.0, &bot_a.path);
    let (mcp_ho, _lh) = lease_mcp_with_origin(&env.server, &ho_tid.0, &bot_b.path, Some(&ho_orig));

    let (own_b, _) =
        seed_closed_session(&env.home, &bot_b.path, "rules", Some("B Main"), None).await;
    let (own_a, _) =
        seed_closed_session(&env.home, &bot_a.path, "rules", Some("A Main"), None).await;
    let (proj_s, _) =
        seed_closed_session(&env.home, &env.proj, "rules", Some("Proj Sess"), None).await;

    for target in [&own_b, &own_a] {
        let e_send = mcp_ho
            .err(
                "session_send",
                json!({"session_id": target, "message": "hi"}),
            )
            .await;
        let e_sw = mcp_ho
            .err(
                "session_switch_runtime",
                json!({"session_id": target, "runtime": "agy"}),
            )
            .await;
        assert!(
            e_send.contains("handoff") && e_sw.contains("handoff"),
            "{e_send} | {e_sw}"
        );
        assert!(access_cards(&ho_live).is_empty());
    }

    let (ho_closed, _) = seed_closed_session(
        &env.home,
        &bot_b.path,
        "rules",
        Some("A->B Handoff"),
        Some((&a_tid.0, Some(&bot_a.id))),
    )
    .await;
    assert_eq!(
        mcp_a
            .ok(
                "session_send",
                json!({"session_id": &ho_closed, "message": "from sender"})
            )
            .await
            .1["delivered"],
        json!("sent")
    );
    assert!(access_cards(&a_live).is_empty());

    super::super::bots::handle(&env.server, "bots/delete", json!({"bot_id": &bot_a.id}))
        .await
        .unwrap();

    let e_start = mcp_ho
        .err(
            "session_start",
            json!({"project": "ProjA", "prompt": "after delete", "worktree": false}),
        )
        .await;
    let e_send = mcp_ho
        .err(
            "session_send",
            json!({"session_id": &proj_s, "message": "after delete"}),
        )
        .await;
    let e_sw = mcp_ho
        .err(
            "session_switch_runtime",
            json!({"session_id": &proj_s, "runtime": "agy"}),
        )
        .await;
    for err in [&e_start, &e_send, &e_sw] {
        assert!(
            err.contains("deleted") && err.contains(&bot_a.id),
            "expected deleted sender error, got: {err}"
        );
    }
    assert!(access_cards(&ho_live).is_empty());
    let targets_after = mcp_ho.ok("session_targets", json!({})).await.1;
    assert!(
        targets_after["projects"]
            .as_array()
            .unwrap()
            .iter()
            .all(|p| p.get("access").is_none())
    );
    env.server.shutdown_all().await;
}

async fn assert_handoff_creates_for_runtime(
    target_rt: &str,
    host_mode: &str,
    caller_mode: &str,
    target_bot_mode: Option<&str>,
    want_mode: &str,
    by_id: bool,
) {
    let env = AccessEnv::new(host_mode);
    let (model, thinking) = if target_rt == "chui" {
        let p = "[alpha]\nwire = \"openai-completions\"\nbase_url = \"http://127.0.0.1:9\"\napi_key = \"sk-test\"\nmodels = [{ id = \"m1\", context_window = 128000, max_output = 4096 }, { id = \"m2\", context_window = 128000, max_output = 4096, reasoning = true }]\n";
        fs::write(env.home.join("providers.toml"), p).unwrap();
        (Some("alpha/m2".into()), Some(ThinkingLevel::High))
    } else {
        (None, None)
    };
    let bot_a = create_bot(&env.server, "SenderBot");
    let bot_b = create_bot_with(
        &env.server,
        BotCreateParams {
            name: format!("Recv-{target_rt}"),
            runtime: Some(target_rt.into()),
            model: model.clone(),
            thinking,
            permission_mode: target_bot_mode.map(str::to_owned),
            ..Default::default()
        },
    );
    assert!(bot_b.first_run);
    assert!(bot_b.chat_session_id.is_none());

    let (a_tid, a_live) =
        open_live_with_mode(&env.server, None, bot_a.path.clone(), caller_mode).await;
    env.hold(&a_live);
    let (mcp_a, _la) = lease_mcp(&env.server, &a_tid.0, &bot_a.path);

    let bot_arg = if by_id { &bot_b.id } else { &bot_b.name };
    let res = mcp_a
        .ok(
            "handoff_to_bot",
            json!({"bot": bot_arg, "task": "audit deploy", "title": "Deploy Audit"}),
        )
        .await
        .1;
    let sid = res["session_id"].as_str().unwrap().to_owned();
    let stid = ThreadId(sid.clone());
    assert_eq!(res["bot"], json!(&bot_b.name));
    assert_eq!(res["project"], json!(&bot_b.name));
    assert_eq!(res["runtime"], json!(target_rt));
    assert_eq!(res["title"], json!("Deploy Audit"));
    if let Some(m) = &model {
        assert_eq!(res["model"], json!(m));
    }
    assert!(res.get("branch").is_none());
    assert_eq!(
        Path::new(res["cwd"].as_str().unwrap())
            .canonicalize()
            .unwrap(),
        bot_b.path.canonicalize().unwrap()
    );
    assert_eq!(read_worker_mode(&env.server, &stid).await, want_mode);

    if target_rt != "chui" {
        wait_until(|| env.server.live(&stid).is_err(), "handoff worker closes").await;
    } else {
        if let Ok(live) = env.server.live(&stid) {
            wait_for(&live, |p| p.core().thinking() == thinking).await;
        }
        env.server.force_close(&stid).await;
    }

    let path = find_session_file_sync(&env.home, &sid, &CancellationToken::new()).unwrap();
    let store = SessionStore::open_read_only(&path, &CancellationToken::new()).unwrap();
    assert_eq!(
        store.header().cwd.canonicalize().unwrap(),
        bot_b.path.canonicalize().unwrap()
    );
    assert_eq!(
        store.header().origin,
        Some(SessionOrigin {
            session_id: a_tid.0.clone(),
            bot_id: Some(bot_a.id.clone()),
        })
    );
    assert_eq!(
        tiechui_session::stored_permission_mode(&store),
        Some(want_mode)
    );
    let (_, read) = mcp_a.read(&sid).await;
    let first_user = read["turns"][0]["user"].as_str().unwrap();
    assert!(
        first_user.starts_with("[来自 Bot SenderBot 的交接]")
            && first_user.contains("audit deploy"),
        "{first_user}"
    );

    wait_until(|| live_started(&a_live).len() == 1, "started item").await;
    let started = live_started(&a_live);
    assert_eq!(started.len(), 1);
    assert_eq!(started[0].session_id, stid);
    assert_eq!(started[0].bot_id.as_deref(), Some(bot_b.id.as_str()));
    assert_eq!(started[0].project, bot_b.name);
    assert_eq!(started[0].runtime, target_rt);
    assert!(started[0].branch.is_none());

    let bot_b_after = env.server.workspace.bots().unwrap().get(&bot_b.id).unwrap();
    assert!(bot_b_after.first_run, "handoff must not flip first_run");
    assert!(
        bot_b_after.chat_session_id.is_none(),
        "handoff must not touch main chat"
    );
    env.server.shutdown_all().await;
}

#[tokio::test]
async fn bot_handoff_access_creates_session_chui() {
    assert_handoff_creates_for_runtime("chui", "auto", "yolo", Some("rules"), "rules", false).await;
}

#[tokio::test]
async fn bot_handoff_access_creates_session_codex() {
    assert_handoff_creates_for_runtime("codex", "auto", "yolo", None, "auto", true).await;
}

#[tokio::test]
async fn bot_handoff_access_creates_session_claude() {
    assert_handoff_creates_for_runtime("claude", "yolo", "rules", Some("yolo"), "rules", false)
        .await;
}

#[tokio::test]
async fn bot_handoff_access_creates_session_agy() {
    assert_handoff_creates_for_runtime("agy", "rules", "yolo", Some("auto"), "auto", true).await;
}

fn session_notices_in(turns: &[tiechui_protocol::Turn]) -> Vec<NotificationItem> {
    notices_of(turns)
        .into_iter()
        .flat_map(|bg| bg.notifications)
        .filter(|n| n.source == NotificationSource::Session)
        .collect()
}

fn session_notices_of(live: &Live) -> Vec<NotificationItem> {
    session_notices_in(lock(&live.projection).core().completed_turns())
}

fn persisted_session_notices(path: &Path) -> Vec<NotificationItem> {
    let store = SessionStore::open_read_only(path, &CancellationToken::new()).unwrap();
    session_notices_in(&tiechui_runtime::turns(&store))
}

fn first_holder_id(live: &Live) -> u64 {
    lock(&live.clients).holders.iter().copied().next().unwrap()
}

fn persisted_turns_count(path: &Path) -> usize {
    let store = SessionStore::open_read_only(path, &CancellationToken::new()).unwrap();
    tiechui_runtime::turns(&store).len()
}

fn codex_turn_steps(thread: &str, turn: &str, approval_id: Option<i64>, text: &str) -> Vec<Value> {
    let mut steps = vec![
        json!({"expect": {"method": "turn/start"}}),
        json!({"emit": {"id": "$id", "result": {"turn": {"id": turn, "items": [], "status": "inProgress"}}}}),
        json!({"emit": {"method": "turn/started", "params": {"threadId": thread, "turn": {"id": turn, "items": [], "status": "inProgress"}}}}),
    ];
    if let Some(aid) = approval_id {
        steps.extend([
            json!({"emit": {"id": aid, "method": "item/commandExecution/requestApproval", "params": {"threadId": thread, "turnId": turn, "itemId": format!("c{aid}"), "command": "echo hold"}}}),
            json!({"expect": {"id": aid, "result": {"decision": "accept"}}}),
        ]);
    }
    steps.extend([
        json!({"emit": {"method": "item/completed", "params": {"threadId": thread, "turnId": turn, "item": {"type": "agentMessage", "id": format!("am-{turn}"), "text": text}}}}),
        codex_turn_done(thread, turn),
    ]);
    steps
}

fn write_gated_codex_child(root: &Path) {
    let mut cs = codex_handshake_steps("thr-child");
    cs.extend(codex_turn_steps("thr-child", "t1", Some(91), "child-done"));
    write_ndjson(&root.join("codex.ndjson"), &cs);
}

fn claude_gated_first_turn(mid: &str, text: &str) -> Vec<Value> {
    let mut s = claude_turn(mid, Some(text));
    s.splice(
        3..3,
        [
            json!({"emit": {"type": "control_request", "request_id": "cr-ho-1", "request": {"subtype": "can_use_tool", "tool_name": "Bash", "input": {"command": "echo hold"}, "tool_use_id": "tu-ho-1"}}}),
            json!({"expect": {"type": "control_response", "response": {"subtype": "success", "request_id": "cr-ho-1"}}}),
        ],
    );
    s
}

fn agy_perm_step() -> Value {
    json!({"permission": {
        "toolCall": {"toolCallId": "tc-ho", "title": "hold"},
        "options": [{"optionId": "allow_once", "name": "Allow", "kind": "allow_once"}]
    }})
}

fn agy_text_step(text: &str) -> Value {
    json!({"notify": {"params": {"update": {"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": text}}}}})
}

fn configure_external_handoff_scripts(root: &Path, target_rt: &str) -> &'static str {
    let child_rt = if target_rt == "codex" { "agy" } else { "codex" };
    match target_rt {
        "codex" => {
            let mut s = codex_handshake_steps("thr-ho-b");
            s.extend(codex_turn_steps("thr-ho-b", "t1", Some(71), "dispatched"));
            s.extend(codex_turn_steps("thr-ho-b", "t2", None, "final-answer"));
            write_ndjson(&root.join("codex.ndjson"), &s);
            let agy_sc = json!({"cliVersion": "1.5.14", "turns": [
                {"steps": [agy_perm_step(), agy_text_step("child-done")]}
            ]});
            fs::write(root.join("agy-scenario.json"), agy_sc.to_string()).unwrap();
        }
        "claude" => {
            let mut s = claude_init("claude-fake");
            s.extend(claude_gated_first_turn("m-ho-1", "dispatched"));
            s.extend(claude_turn("m-ho-2", Some("final-answer")));
            write_ndjson(&root.join("claude.ndjson"), &s);
            write_gated_codex_child(root);
        }
        "agy" => {
            let agy_sc = json!({"cliVersion": "1.5.14", "turns": [
                {"steps": [agy_perm_step(), agy_text_step("dispatched")]},
                {"steps": [agy_text_step("final-answer")]}
            ]});
            fs::write(root.join("agy-scenario.json"), agy_sc.to_string()).unwrap();
            write_gated_codex_child(root);
        }
        other => panic!("unexpected external runtime {other}"),
    }
    child_rt
}

async fn assert_handoff_settled_once(
    env: &AccessEnv,
    a_live: &Live,
    b_other: &Live,
    b_tid: &ThreadId,
    b_path: &Path,
    want_rt: &str,
    want_outcome: NotificationOutcome,
) {
    wait_until(
        || {
            session_notices_of(a_live).len() == 1
                && lock(&a_live.projection).state() == LiveState::Idle
        },
        "A receives handoff completion notice",
    )
    .await;
    wait_until(|| env.server.live(b_tid).is_err(), "B closes after finish").await;
    let a_notices = session_notices_of(a_live);
    assert_eq!(a_notices.len(), 1);
    assert_eq!(a_notices[0].task_id, b_tid.0);
    assert_eq!(a_notices[0].outcome, want_outcome);
    assert_eq!(
        a_notices[0]
            .detail
            .as_ref()
            .and_then(|d| d.runtime.as_deref()),
        Some(want_rt)
    );
    tokio::time::sleep(Duration::from_millis(650)).await;
    assert_eq!(session_notices_of(a_live).len(), 1);
    assert!(session_notices_of(b_other).is_empty());
    assert!(b_path.is_file());
}

async fn assert_waits_then_finishes_child(
    env: &AccessEnv,
    (a_live, b_other): (&Live, &Live),
    (b_tid, b_live): (&ThreadId, &Live),
    (c_tid, c_live): (&ThreadId, &Live),
    target_rt: &str,
) {
    wait_for(b_live, |p| {
        p.core().completed_turns().len() == 1 && p.state() == LiveState::Idle
    })
    .await;
    tokio::time::sleep(Duration::from_millis(650)).await;
    assert!(
        env.server.live(b_tid).is_ok(),
        "{target_rt}: handoff B must stay open while child C is waiting"
    );
    assert!(
        session_notices_of(a_live).is_empty(),
        "{target_rt}: A must not get notice while child C is waiting"
    );
    assert!(session_notices_of(b_other).is_empty());

    allow_next_approval(&env.server, c_tid, c_live).await;
    assert_handoff_settled_once(
        env,
        a_live,
        b_other,
        b_tid,
        &b_live.path,
        target_rt,
        NotificationOutcome::Completed,
    )
    .await;
    let b_notices = persisted_session_notices(&b_live.path);
    assert_eq!(b_notices.len(), 1);
    assert_eq!(b_notices[0].task_id, c_tid.0);
    assert_eq!(persisted_turns_count(&b_live.path), 2);
}

async fn assert_handoff_run_external(target_rt: &str) {
    let env = AccessEnv::new("auto");
    let child_rt = configure_external_handoff_scripts(&env.root, target_rt);
    let bot_a = create_bot(&env.server, &format!("RunA-{target_rt}"));
    let bot_b = create_bot_with(
        &env.server,
        BotCreateParams {
            name: format!("RunB-{target_rt}"),
            runtime: Some(target_rt.into()),
            permission_mode: Some("auto".into()),
            ..Default::default()
        },
    );
    grant_bot_project(&env.home, &bot_a.id, &env.proj, "auto");
    grant_bot_project(&env.home, &bot_b.id, &env.proj, "auto");

    let (a_tid, a_live, _) = env.open_chui_bot(&bot_a, "auto", true).await;
    let (_, b_other, _) = env.open_chui_bot(&bot_b, "auto", true).await;
    let (mcp_a, _la) = lease_mcp(&env.server, &a_tid.0, &bot_a.path);

    let ho = mcp_a
        .ok(
            "handoff_to_bot",
            json!({"bot": &bot_b.name, "task": "run project work"}),
        )
        .await
        .1;
    let b_tid = ThreadId(ho["session_id"].as_str().unwrap().into());
    let b_live = env.server.live(&b_tid).unwrap();

    wait_for(&b_live, |p| p.has_pending_approval()).await;
    let b_tok = env.server.builtin_mcp.lease_token(&b_tid).unwrap();
    let mcp_b = Mcp::from_token(&env.server, b_tok);
    let started = mcp_b
        .ok(
            "session_start",
            json!({"project": "ProjA", "prompt": "child work", "runtime": child_rt, "worktree": false}),
        )
        .await
        .1;
    let c_tid = ThreadId(started["session_id"].as_str().unwrap().into());
    let c_live = env.server.live(&c_tid).unwrap();
    wait_for(&c_live, |p| p.has_pending_approval()).await;

    allow_next_approval(&env.server, &b_tid, &b_live).await;
    assert_waits_then_finishes_child(
        &env,
        (&a_live, &b_other),
        (&b_tid, &b_live),
        (&c_tid, &c_live),
        target_rt,
    )
    .await;
    env.server.shutdown_all().await;
}

#[tokio::test]
async fn bot_handoff_run_chui() {
    let env = AccessEnv::new("auto");
    write_gated_codex_child(&env.root);
    let bot_a = create_bot(&env.server, "RunA-chui");
    let bot_b = create_bot(&env.server, "RunB-chui");
    grant_bot_project(&env.home, &bot_a.id, &env.proj, "auto");
    grant_bot_project(&env.home, &bot_b.id, &env.proj, "auto");

    let (a_tid, a_live, _) = env.open_chui_bot(&bot_a, "auto", true).await;
    let (_, b_other, _) = env.open_chui_bot(&bot_b, "auto", true).await;

    let actions = vec![
        NativeAction::ToolCalls(vec![ModelToolCall {
            id: "tc-start".into(),
            name: "session_start".into(),
            arguments: json!({"project": "ProjA", "prompt": "child work", "runtime": "codex", "worktree": false}),
            opaque: None,
        }]),
        NativeAction::Text("dispatched child"),
        NativeAction::Text("handoff final answer"),
    ];
    let (b_tid, b_live, _) =
        start_native_handoff_for_case(&env, &a_tid, &bot_a, &bot_b, actions, false).await;

    wait_until(|| !live_started(&b_live).is_empty(), "B starts C").await;
    let c_tid = live_started(&b_live)[0].session_id.clone();
    let c_live = env.server.live(&c_tid).unwrap();
    wait_for(&c_live, |p| p.has_pending_approval()).await;

    assert_waits_then_finishes_child(
        &env,
        (&a_live, &b_other),
        (&b_tid, &b_live),
        (&c_tid, &c_live),
        "chui",
    )
    .await;
    env.server.shutdown_all().await;
}

#[tokio::test]
async fn bot_handoff_run_codex() {
    assert_handoff_run_external("codex").await;
}

#[tokio::test]
async fn bot_handoff_run_claude() {
    assert_handoff_run_external("claude").await;
}

#[tokio::test]
async fn bot_handoff_run_agy() {
    assert_handoff_run_external("agy").await;
}

#[derive(Clone, Copy)]
enum HandoffFinishCase {
    NoDispatch,
    ChildStoppedByUser,
    ChildDeletedByUser,
    CardRefused,
    CardWithdrawn,
    BotStopsOwnChild,
    LastTurnFailed,
}

async fn start_native_handoff_for_case(
    env: &AccessEnv,
    a_tid: &ThreadId,
    bot_a: &BotRecord,
    bot_b: &BotRecord,
    actions: Vec<NativeAction>,
    hold: bool,
) -> (ThreadId, Arc<Live>, SessionOrigin) {
    let origin = SessionOrigin {
        session_id: a_tid.0.clone(),
        bot_id: Some(bot_a.id.clone()),
    };
    let kind = CallerKind::Handoff {
        bot_id: bot_b.id.clone(),
        from_bot_id: bot_a.id.clone(),
    };
    let prov = InMemoryProvider::new(actions);
    let (b_tid, b_live) = env
        .open_native_with_caller(&bot_b.path, Some(origin.clone()), kind, prov, "auto", hold)
        .await;
    send_tracked(
        &env.server,
        &a_tid.0,
        &b_tid,
        &b_live,
        "[来自 Bot A 的交接]\nwork".into(),
        false,
        Some(NoticeRequester {
            session_id: a_tid.clone(),
            bot_id: Some(bot_a.id.clone()),
        }),
    )
    .await
    .unwrap();
    if !hold {
        env.server.arm_headless_idle_close(&b_tid, &b_live);
    }
    (b_tid, b_live, origin)
}

async fn spawn_gated_child_for_handoff(
    env: &AccessEnv,
    b_tid: &ThreadId,
    bot_b: &BotRecord,
    b_origin: &SessionOrigin,
) -> (ThreadId, Arc<Live>, Arc<Notify>) {
    let (in_n, rel) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    let c_prov = InMemoryProvider::new(vec![NativeAction::WaitAndText(
        in_n.clone(),
        rel.clone(),
        "child-ok",
    )]);
    let c_orig = SessionOrigin {
        session_id: b_tid.0.clone(),
        bot_id: Some(bot_b.id.clone()),
    };
    let (c_tid, c_live) = attach_in_memory_native_with(
        &env.server,
        &env.home,
        &env.proj,
        c_prov,
        Some(c_orig),
        None,
        |_, _| None,
    )
    .await;
    let (mcp_b, _lb) = lease_mcp_with_origin(&env.server, &b_tid.0, &bot_b.path, Some(b_origin));
    let res = mcp_b
        .ok(
            "session_send",
            json!({"session_id": &c_tid.0, "message": "go"}),
        )
        .await
        .1;
    assert_eq!(res["delivered"], json!("sent"));
    in_n.notified().await;
    (c_tid, c_live, rel)
}

async fn run_finish_case(case: HandoffFinishCase) {
    let env = AccessEnv::new("auto");
    let bot_a = create_bot(&env.server, "FinA");
    let bot_b = create_bot(&env.server, "FinB");
    grant_bot_project(&env.home, &bot_a.id, &env.proj, "auto");
    grant_bot_project(&env.home, &bot_b.id, &env.proj, "auto");

    let (a_tid, a_live, _) = env.open_chui_bot(&bot_a, "auto", true).await;
    let (_, b_other, _) = env.open_chui_bot(&bot_b, "auto", true).await;

    let (b_in, b_rel) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    let (b_actions, want_outcome, want_b_turns) = finish_case_plan(case, &b_in, &b_rel);
    let (b_tid, b_live, b_orig) =
        start_native_handoff_for_case(&env, &a_tid, &bot_a, &bot_b, b_actions, false).await;
    let b_path = b_live.path.clone();

    drive_finish_case(
        &env,
        case,
        (&b_tid, &b_live, &b_orig),
        (&b_in, &b_rel),
        &a_live,
        &bot_b,
    )
    .await;
    assert_handoff_settled_once(
        &env,
        &a_live,
        &b_other,
        &b_tid,
        &b_path,
        "chui",
        want_outcome,
    )
    .await;
    assert_eq!(persisted_turns_count(&b_path), want_b_turns);
    env.server.shutdown_all().await;
}

fn finish_case_plan(
    case: HandoffFinishCase,
    b_in: &Arc<Notify>,
    b_rel: &Arc<Notify>,
) -> (Vec<NativeAction>, NotificationOutcome, usize) {
    let wait_t1 = || NativeAction::WaitAndText(b_in.clone(), b_rel.clone(), "dispatched");
    match case {
        HandoffFinishCase::NoDispatch => (
            vec![NativeAction::Text("direct answer")],
            NotificationOutcome::Completed,
            1,
        ),
        HandoffFinishCase::CardRefused | HandoffFinishCase::CardWithdrawn => {
            let (outcome, turns) = if matches!(case, HandoffFinishCase::CardRefused) {
                (NotificationOutcome::Completed, 2)
            } else {
                (NotificationOutcome::Stopped, 1)
            };
            (
                vec![
                    NativeAction::ToolCalls(vec![ModelToolCall {
                        id: "tc-plain".into(),
                        name: "session_start".into(),
                        arguments: json!({"project": "Plain", "prompt": "need grant", "runtime": "agy", "worktree": false}),
                        opaque: None,
                    }]),
                    NativeAction::Text("waiting for grant"),
                    NativeAction::Text("after refusal"),
                ],
                outcome,
                turns,
            )
        }
        HandoffFinishCase::LastTurnFailed => (
            vec![wait_t1(), NativeAction::Fail("turn-2-boom")],
            NotificationOutcome::Failed,
            2,
        ),
        HandoffFinishCase::ChildStoppedByUser | HandoffFinishCase::ChildDeletedByUser => (
            vec![wait_t1(), NativeAction::Text("handled")],
            NotificationOutcome::Completed,
            2,
        ),
        HandoffFinishCase::BotStopsOwnChild => (vec![wait_t1()], NotificationOutcome::Completed, 1),
    }
}

async fn drive_finish_case(
    env: &AccessEnv,
    case: HandoffFinishCase,
    (b_tid, b_live, b_orig): (&ThreadId, &Live, &SessionOrigin),
    (b_in, b_rel): (&Arc<Notify>, &Arc<Notify>),
    a_live: &Live,
    bot_b: &BotRecord,
) {
    match case {
        HandoffFinishCase::NoDispatch => {}
        HandoffFinishCase::CardRefused | HandoffFinishCase::CardWithdrawn => {
            wait_for(b_live, |p| {
                p.core().completed_turns().len() == 1 && p.has_pending_approval()
            })
            .await;
            tokio::time::sleep(Duration::from_millis(650)).await;
            assert!(env.server.live(b_tid).is_ok() && session_notices_of(a_live).is_empty());
            if matches!(case, HandoffFinishCase::CardRefused) {
                let aid = access_cards(b_live)[0].0.clone();
                env.submit_answer(
                    b_tid,
                    &aid,
                    ApprovalDecision::Deny {
                        reason: Some("no".into()),
                    },
                )
                .await
                .unwrap();
            } else {
                env.server.submit(b_tid, Op::InterruptIdle).await.unwrap();
            }
        }
        _ => {
            b_in.notified().await;
            let (c_tid, c_live, c_rel) =
                spawn_gated_child_for_handoff(env, b_tid, bot_b, b_orig).await;
            b_rel.notify_one();
            wait_for(b_live, |p| {
                p.core().completed_turns().len() == 1 && p.state() == LiveState::Idle
            })
            .await;
            tokio::time::sleep(Duration::from_millis(650)).await;
            assert!(env.server.live(b_tid).is_ok() && session_notices_of(a_live).is_empty());
            finish_child_case(env, case, (b_tid, bot_b, b_orig), (&c_tid, &c_live, &c_rel)).await;
        }
    }
}

async fn finish_child_case(
    env: &AccessEnv,
    case: HandoffFinishCase,
    (b_tid, bot_b, b_orig): (&ThreadId, &BotRecord, &SessionOrigin),
    (c_tid, c_live, c_rel): (&ThreadId, &Live, &Notify),
) {
    match case {
        HandoffFinishCase::ChildStoppedByUser => {
            let turn_id = active_turn_id(lock(&c_live.projection).core())
                .cloned()
                .unwrap();
            env.server
                .submit(c_tid, Op::Interrupt { turn_id })
                .await
                .unwrap();
        }
        HandoffFinishCase::ChildDeletedByUser => {
            let _ = env
                .server
                .trash(json!({"path": c_live.path.display().to_string()}))
                .await
                .unwrap();
        }
        HandoffFinishCase::BotStopsOwnChild => {
            let (mcp_b, _lb) =
                lease_mcp_with_origin(&env.server, &b_tid.0, &bot_b.path, Some(b_orig));
            let stopped = mcp_b
                .ok("session_stop", json!({"session_id": &c_tid.0}))
                .await
                .1;
            assert_eq!(stopped["stopped"][0]["session_id"], json!(&c_tid.0));
        }
        HandoffFinishCase::LastTurnFailed => c_rel.notify_one(),
        _ => unreachable!(),
    }
}

#[tokio::test]
async fn bot_handoff_run_finish_ways_table() {
    for case in [
        HandoffFinishCase::NoDispatch,
        HandoffFinishCase::ChildStoppedByUser,
        HandoffFinishCase::ChildDeletedByUser,
        HandoffFinishCase::CardRefused,
        HandoffFinishCase::CardWithdrawn,
        HandoffFinishCase::BotStopsOwnChild,
        HandoffFinishCase::LastTurnFailed,
    ] {
        run_finish_case(case).await;
    }
}

async fn start_waiting_handoff_with_child(
    env: &AccessEnv,
    a_tid: &ThreadId,
    bot_a: &BotRecord,
    bot_b: &BotRecord,
    tail: Vec<NativeAction>,
    hold: bool,
) -> (
    ThreadId,
    Arc<Live>,
    SessionOrigin,
    ThreadId,
    Arc<Live>,
    Arc<Notify>,
) {
    let (b_in, b_rel) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    let mut actions = vec![NativeAction::WaitAndText(b_in.clone(), b_rel.clone(), "t1")];
    actions.extend(tail);
    let (b_tid, b_live, b_orig) =
        start_native_handoff_for_case(env, a_tid, bot_a, bot_b, actions, hold).await;
    b_in.notified().await;
    let (c_tid, c_live, c_rel) = spawn_gated_child_for_handoff(env, &b_tid, bot_b, &b_orig).await;
    b_rel.notify_one();
    wait_for(&b_live, |p| {
        p.core().completed_turns().len() == 1 && p.state() == LiveState::Idle
    })
    .await;
    (b_tid, b_live, b_orig, c_tid, c_live, c_rel)
}

async fn assert_keep_running_close_and_limit_while_waiting(
    env: &AccessEnv,
    a_tid: &ThreadId,
    a_live: &Live,
    bot_a: &BotRecord,
    bot_b: &BotRecord,
) {
    let (_, b_other, _) = env.open_chui_bot(bot_b, "auto", true).await;
    let (b_tid, b_live, b_orig, _, _, c_rel) = start_waiting_handoff_with_child(
        env,
        a_tid,
        bot_a,
        bot_b,
        vec![NativeAction::Text("t2")],
        true,
    )
    .await;
    let b_path = b_live.path.clone();
    let b_cid = first_holder_id(&b_live);

    env.server.close_for_client(b_cid, 1, &b_tid, true).await;
    tokio::time::sleep(Duration::from_millis(650)).await;
    assert!(
        env.server.live(&b_tid).is_ok(),
        "closing Bot tab with keep_running=true must keep waiting handoff open"
    );
    assert!(session_notices_of(a_live).is_empty());

    let (rels, active) = spawn_held_workers(env, &env.proj, b_orig.clone(), 7).await;
    let (mcp_a, _la) = lease_mcp(&env.server, &a_tid.0, &bot_a.path);
    let extra = mcp_a
        .ok(
            "session_start",
            json!({"project": "ProjA", "prompt": "8th slot", "runtime": "agy", "worktree": false}),
        )
        .await
        .1;
    let extra_tid = ThreadId(extra["session_id"].as_str().unwrap().into());
    for r in rels {
        r.notify_one();
    }
    for tid in active {
        env.server.force_close(&tid).await;
    }
    wait_until(|| env.server.live(&extra_tid).is_err(), "8th closes").await;
    wait_until(|| session_notices_of(a_live).len() == 1, "8th notice").await;

    c_rel.notify_one();
    wait_until(
        || session_notices_of(a_live).len() == 2 && env.server.live(&b_tid).is_err(),
        "B finishes after keep_running close",
    )
    .await;
    let b_notice = session_notices_of(a_live)
        .into_iter()
        .find(|n| n.task_id == b_tid.0)
        .unwrap();
    assert_eq!(b_notice.outcome, NotificationOutcome::Completed);
    assert!(session_notices_of(&b_other).is_empty());
    assert_eq!(persisted_turns_count(&b_path), 2);
}

async fn assert_close_and_delete_while_waiting_notify_stopped_once(
    env: &AccessEnv,
    a_tid: &ThreadId,
    a_live: &Live,
    bot_a: &BotRecord,
    bot_b: &BotRecord,
) {
    let mut expected = session_notices_of(a_live).len();
    for mode in ["close_child", "trash_child", "trash_card"] {
        let (b_tid, b_live, child_rel) = if mode == "trash_card" {
            let actions = vec![
                NativeAction::ToolCalls(vec![ModelToolCall {
                    id: "tc-c".into(),
                    name: "session_start".into(),
                    arguments: json!({"project": "Plain", "prompt": "card", "runtime": "agy", "worktree": false}),
                    opaque: None,
                }]),
                NativeAction::Text("waiting card"),
            ];
            let (b_tid, b_live, _) =
                start_native_handoff_for_case(env, a_tid, bot_a, bot_b, actions, true).await;
            wait_for(&b_live, |p| {
                p.core().completed_turns().len() == 1 && p.has_pending_approval()
            })
            .await;
            (b_tid, b_live, None)
        } else {
            let (b_tid, b_live, _, _, _, rel) = start_waiting_handoff_with_child(
                env,
                a_tid,
                bot_a,
                bot_b,
                vec![NativeAction::Text("t2")],
                true,
            )
            .await;
            (b_tid, b_live, Some(rel))
        };
        let b_cid = first_holder_id(&b_live);
        if mode == "close_child" {
            env.server.close_for_client(b_cid, 1, &b_tid, false).await;
        } else {
            let _ = env
                .server
                .trash(json!({"path": b_live.path.display().to_string()}))
                .await
                .unwrap();
        }
        expected += 1;
        wait_until(
            || session_notices_of(a_live).len() == expected,
            "A receives stopped notice",
        )
        .await;
        let last = session_notices_of(a_live).pop().unwrap();
        assert_eq!(
            (&*last.task_id, last.outcome),
            (&*b_tid.0, NotificationOutcome::Stopped)
        );
        if let Some(rel) = child_rel {
            rel.notify_one();
        }
        tokio::time::sleep(Duration::from_millis(650)).await;
        assert_eq!(session_notices_of(a_live).len(), expected, "mode={mode}");
    }
}

async fn assert_reload_and_switch_while_waiting(
    env: &AccessEnv,
    a_tid: &ThreadId,
    a_live: &Live,
    bot_a: &BotRecord,
) {
    let mut cx = codex_handshake_steps("thr-sw-ho");
    cx.extend(codex_turn_steps(
        "thr-sw-ho",
        "t-sw",
        None,
        "switched-reply",
    ));
    write_ndjson(&env.root.join("codex.ndjson"), &cx);
    let agy_sc = json!({"cliVersion": "1.5.14", "turns": [
        {"steps": [agy_perm_step(), agy_text_step("agy-t1")]},
        {"steps": [agy_text_step("unused")]}
    ]});
    fs::write(env.root.join("agy-scenario.json"), agy_sc.to_string()).unwrap();

    let bot_sw = create_bot_with(
        &env.server,
        BotCreateParams {
            name: "RecvSw".into(),
            runtime: Some("agy".into()),
            permission_mode: Some("auto".into()),
            ..Default::default()
        },
    );
    grant_bot_project(&env.home, &bot_sw.id, &env.proj, "auto");

    let (mcp_a, _la) = lease_mcp(&env.server, &a_tid.0, &bot_a.path);
    let ho = mcp_a
        .ok(
            "handoff_to_bot",
            json!({"bot": &bot_sw.name, "task": "switch while waiting"}),
        )
        .await
        .1;
    let b_tid = ThreadId(ho["session_id"].as_str().unwrap().into());
    let b_live = env.server.live(&b_tid).unwrap();
    let b_orig = SessionOrigin {
        session_id: a_tid.0.clone(),
        bot_id: Some(bot_a.id.clone()),
    };
    wait_for(&b_live, |p| p.has_pending_approval()).await;
    let (_, _, c_rel) = spawn_gated_child_for_handoff(env, &b_tid, &bot_sw, &b_orig).await;
    allow_next_approval(&env.server, &b_tid, &b_live).await;
    wait_for(&b_live, |p| {
        p.core().completed_turns().len() == 1 && p.state() == LiveState::Idle
    })
    .await;

    let before = session_notices_of(a_live).len();
    let reloaded = env.server.reload_for(&b_tid, None).await.unwrap();
    assert!(env.server.live(&b_tid).is_ok() && !Arc::ptr_eq(&reloaded, &b_live));
    let cid = env.hold(&reloaded);
    let req = ClientRequest {
        client_id: cid,
        seq: 1,
    };
    env.server
        .switch_runtime(
            Some(req),
            ReplaceKeeper::Client(req),
            &b_tid,
            "codex".into(),
            SessionConfigParams::default(),
        )
        .await
        .unwrap();
    env.server.close_for_client(cid, 2, &b_tid, true).await;
    tokio::time::sleep(Duration::from_millis(650)).await;
    assert!(
        env.server.live(&b_tid).is_ok() && session_notices_of(a_live).len() == before,
        "switched headless handoff B must stay open and not notify early"
    );

    c_rel.notify_one();
    wait_until(
        || session_notices_of(a_live).len() == before + 1 && env.server.live(&b_tid).is_err(),
        "switched B notifies A and closes",
    )
    .await;
    let last = session_notices_of(a_live).pop().unwrap();
    assert_eq!(last.task_id, b_tid.0);
    assert_eq!(last.outcome, NotificationOutcome::Completed);
    assert_eq!(
        last.detail.as_ref().and_then(|d| d.runtime.as_deref()),
        Some("codex")
    );
}

#[tokio::test]
async fn bot_handoff_run_close_reload_switch_and_limit_while_waiting() {
    let env = AccessEnv::new("auto");
    let bot_a = create_bot(&env.server, "LifeA");
    let bot_b = create_bot(&env.server, "LifeB");
    grant_bot_project(&env.home, &bot_a.id, &env.proj, "auto");
    grant_bot_project(&env.home, &bot_b.id, &env.proj, "auto");
    let (a_tid, a_live, _) = env.open_chui_bot(&bot_a, "auto", true).await;

    assert_keep_running_close_and_limit_while_waiting(&env, &a_tid, &a_live, &bot_a, &bot_b).await;
    assert_close_and_delete_while_waiting_notify_stopped_once(
        &env, &a_tid, &a_live, &bot_a, &bot_b,
    )
    .await;
    assert_reload_and_switch_while_waiting(&env, &a_tid, &a_live, &bot_a).await;
    env.server.shutdown_all().await;
}

#[tokio::test]
async fn bot_handoff_run_delete_receiving_bot_while_waiting() {
    let env = AccessEnv::new("auto");
    let bot_a = create_bot(&env.server, "DelSender");
    grant_bot_project(&env.home, &bot_a.id, &env.proj, "auto");
    let (a_tid, a_live, _) = env.open_chui_bot(&bot_a, "auto", true).await;

    for (idx, (delete_folder, name)) in [(false, "DelRecvKeep"), (true, "DelRecvTrash")]
        .into_iter()
        .enumerate()
    {
        let bot_b = create_bot(&env.server, name);
        grant_bot_project(&env.home, &bot_b.id, &env.proj, "auto");
        let tail = vec![NativeAction::Text("t2")];
        let (b_tid, _, _, c_tid, c_live, c_rel) =
            start_waiting_handoff_with_child(&env, &a_tid, &bot_a, &bot_b, tail, false).await;
        assert!(env.server.live(&b_tid).is_ok());

        let req = json!({"bot_id": &bot_b.id, "delete_folder": delete_folder});
        super::super::bots::handle(&env.server, "bots/delete", req)
            .await
            .unwrap();

        assert!(env.server.live(&b_tid).is_err());
        assert!(env.server.live(&c_tid).is_ok());
        assert_eq!(lock(&c_live.projection).state(), LiveState::Running);

        let want = idx + 1;
        wait_until(
            || session_notices_of(&a_live).len() == want,
            "A receives stopped notice after bots/delete",
        )
        .await;
        let got = session_notices_of(&a_live).pop().unwrap();
        assert_eq!(got.task_id, b_tid.0);
        assert_eq!(got.outcome, NotificationOutcome::Stopped);
        assert!(env.server.live(&c_tid).is_ok());
        assert_eq!(lock(&c_live.projection).state(), LiveState::Running);

        c_rel.notify_one();
        wait_for(&c_live, |p| {
            !p.core().completed_turns().is_empty() && p.state() == LiveState::Idle
        })
        .await;
        wait_until(
            || !env.server.orchestration.notices.has_tracked(),
            "NoticeTracker clears after child ends",
        )
        .await;
        tokio::time::sleep(Duration::from_millis(650)).await;
        assert_eq!(
            session_notices_of(&a_live).len(),
            want,
            "delete_folder={delete_folder}"
        );
        assert!(env.server.live(&b_tid).is_err());
        assert!(!env.server.orchestration.notices.has_tracked());
        env.server.force_close(&c_tid).await;
    }
    env.server.shutdown_all().await;
}
