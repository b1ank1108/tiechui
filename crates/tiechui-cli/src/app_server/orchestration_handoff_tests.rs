#![cfg(all(unix, feature = "workspace", feature = "fake-runtime"))]

use std::fs;
use std::path::Path;
use std::sync::Arc;

use axum::http::StatusCode;
use serde_json::{Value, json};
use tiechui_model::ToolCall as ModelToolCall;
use tiechui_protocol::app::{BotCreateParams, BotRecord, BotUpdateParams, LiveState};
use tiechui_protocol::{
    ApprovalRequest, BotAccessAction, BotAccessBot, BotAccessScope, EventKind, Item, ItemId,
    KnownItem, NotificationOutcome, SubagentItem, ThinkingLevel, ThreadId,
};
use tiechui_session::{SessionOrigin, SessionStore};
use tokio_util::sync::CancellationToken;

use super::super::{
    Live, Server,
    bot_sessions::{bot_permission_tests::open_live_with_mode, find_session_file_sync},
    bot_worktrees::bot_permission_tests::inner::read_worker_mode,
    builtin_mcp::tests::mcp_dispatch,
    delivery::{
        active_turn_id,
        tests::{attach_in_memory_native_with, submit_follow_up},
    },
    lock,
    orchestration::tests::{Mcp, create_bot, grant_bot_project, lease_mcp, lease_mcp_with_origin},
    orchestration_notices::tests::wait_until,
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
