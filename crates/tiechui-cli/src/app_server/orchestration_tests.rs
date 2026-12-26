#[cfg(feature = "workspace")]
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use axum::http::StatusCode;
use serde_json::{Value, json};
use tiechui_model::{Content, Message, ModelId, Role, StopReason, ToolCall as ModelToolCall};
#[cfg(all(unix, feature = "workspace", feature = "fake-runtime"))]
use tiechui_protocol::{BotProjectEntry, InputContent, InputDelivery, Op};
#[cfg(feature = "workspace")]
use tiechui_protocol::{BtwView, app::Snapshot};
use tiechui_protocol::{Item, ItemId, KnownItem, PLAN_EVENT, SubagentItem, ThreadId, Turn};
use tiechui_session::{EntryKind, ModelRef, SessionOrigin, SessionStore};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

#[cfg(feature = "workspace")]
use super::super::{
    AttachHolder, SessionConfigParams,
    btw_tests::wait_btw_idle,
    tests::sse_chat,
    worktree_tests::{init_repo, run_user_turn, setup_mock_server_and_client, sse_tool_calls},
};
use super::super::{
    Server, bot_sessions::bot_permission_tests::write_test_home, builtin_mcp::tests::mcp_dispatch,
};
#[cfg(all(unix, feature = "workspace", feature = "fake-runtime"))]
use super::super::{
    bot_sessions::bot_permission_tests::{
        codex_handshake_steps, codex_turn_done, codex_turn_start, install_fake_claude_script,
        install_fake_codex_script, open_live_with_mode,
    },
    delivery::{
        active_turn_id,
        tests::{server_with_bin, setup_bin_env, submit_follow_up},
    },
    orchestration_control::tests::claude_init,
    wait_projection,
};
use super::*;
use crate::session_tools::{DISPATCHED_REFUSAL, SessionAccess, mcp_tool_defs};

pub(in crate::app_server) struct Mcp<'a>(&'a Server, String);

impl<'a> Mcp<'a> {
    pub(in crate::app_server) fn from_token(server: &'a Server, token: String) -> Self {
        Self(server, token)
    }
    pub(in crate::app_server) fn token(&self) -> &str {
        &self.1
    }
    pub(in crate::app_server) async fn call(
        &self,
        name: &str,
        args: Value,
    ) -> Result<(String, Value), String> {
        let req = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
                         "params": {"name": name, "arguments": args}});
        let (st, resp) = mcp_dispatch(&self.0.builtin_mcp, Some(&self.1), req).await;
        assert_eq!(st, StatusCode::OK);
        let res = &resp["result"];
        let text = res["content"][0]["text"].as_str().unwrap().to_owned();
        if res["isError"] == json!(true) {
            return Err(text);
        }
        assert_eq!(res["isError"], json!(false), "{resp}");
        assert!(res.get("structuredContent").is_none(), "{resp}");
        Ok((text.clone(), serde_json::from_str(&text).unwrap()))
    }
    pub(in crate::app_server) async fn ok(&self, name: &str, args: Value) -> (String, Value) {
        self.call(name, args).await.unwrap()
    }
    pub(in crate::app_server) async fn err(&self, name: &str, args: Value) -> String {
        self.call(name, args).await.unwrap_err()
    }
    pub(in crate::app_server) async fn read(&self, sid: &str) -> (String, Value) {
        self.ok("session_read", json!({"session_id": sid})).await
    }
    #[cfg(all(unix, feature = "workspace", feature = "fake-runtime"))]
    async fn targets(&self, rt: Option<&str>) -> Value {
        let args = rt.map_or_else(|| json!({}), |r| json!({"runtime": r}));
        self.ok("session_targets", args).await.1
    }
    #[cfg(all(unix, feature = "workspace", feature = "fake-runtime"))]
    async fn list_ids(&self, args: Value) -> Vec<String> {
        let v = self.ok("session_list", args).await.1;
        pluck(&v, "sessions", "session_id")
    }
}

fn pluck(val: &Value, arr: &str, key: &str) -> Vec<String> {
    let items = val[arr].as_array().unwrap();
    items
        .iter()
        .map(|x| x[key].as_str().unwrap().into())
        .collect()
}

fn txt(s: &str) -> Content {
    Content::Text {
        text: s.into(),
        opaque: None,
    }
}

fn tc(id: &str, path: &str) -> Content {
    let call = ModelToolCall {
        id: id.into(),
        name: "read".into(),
        arguments: json!({"path": path}),
        opaque: None,
    };
    Content::ToolCall(call)
}

fn push_msg(s: &mut SessionStore, role: Role, content: Vec<Content>) -> String {
    let asst = role == Role::Assistant;
    let model = asst.then(|| ModelRef {
        provider: "alpha".into(),
        model: ModelId("alpha/m1".into()),
    });
    let kind = EntryKind::Message {
        message: Message {
            role,
            content,
            opaque: None,
        },
        usage: None,
        model,
        stop_reason: asst.then_some(StopReason::EndTurn),
        reasoning: None,
        details: None,
    };
    s.append(kind, &CancellationToken::new())
        .unwrap()
        .id
        .clone()
}

fn push_turn(s: &mut SessionStore, u: &str, r: &str) -> String {
    let tid = push_msg(s, Role::User, vec![txt(u)]);
    push_msg(s, Role::Assistant, vec![txt(r)]);
    tid
}

pub(in crate::app_server) fn new_store(
    home: &Path,
    cwd: &Path,
    orig: Option<(&str, Option<&str>)>,
) -> SessionStore {
    let orig = orig.map(|(sid, bot)| SessionOrigin {
        session_id: sid.into(),
        bot_id: bot.map(str::to_owned),
    });
    let c = CancellationToken::new();
    SessionStore::create_for_runtime(home, cwd, None, false, orig, &c).unwrap()
}

pub(in crate::app_server) fn seed(
    home: &Path,
    cwd: &Path,
    orig: Option<(&str, Option<&str>)>,
    u: &str,
    r: &str,
) -> (String, PathBuf, String) {
    let mut s = new_store(home, cwd, orig);
    let (id, path) = (s.header().id.clone(), s.path().to_path_buf());
    (id, path, push_turn(&mut s, u, r))
}

fn huge_100kb() -> String {
    let u = "中文测试\"带引号\"和\\反斜杠\n第二行\t缩进🚀end!\n";
    let out = u.repeat((102 * 1024) / u.len() + 1);
    assert!(out.len() > 100 * 1024);
    out
}

pub(in crate::app_server) fn lease_mcp<'a>(
    s: &'a Server,
    id: &str,
    cwd: &Path,
) -> (Mcp<'a>, Arc<super::super::builtin_mcp::BuiltinMcpLease>) {
    lease_mcp_with_origin(s, id, cwd, None)
}

pub(in crate::app_server) fn lease_mcp_with_origin<'a>(
    s: &'a Server,
    id: &str,
    cwd: &Path,
    origin: Option<&SessionOrigin>,
) -> (Mcp<'a>, Arc<super::super::builtin_mcp::BuiltinMcpLease>) {
    let (hub, tx) = (&s.builtin_mcp, mpsc::channel(1).0);
    let (cfg, l) = hub.issue_lease(id, cwd, "codex", origin, None, tx).unwrap();
    (Mcp(s, cfg.bearer_token), l)
}

fn reader_env() -> (tempfile::TempDir, PathBuf, PathBuf, Arc<Server>) {
    let dir = tempfile::tempdir().unwrap();
    let (home, proj) = (dir.path().join("home"), dir.path().join("proj"));
    fs::create_dir_all(&proj).unwrap();
    write_test_home(&home, Some("rules"));
    (dir, home.clone(), proj, Server::new(home))
}

#[cfg(all(unix, feature = "workspace", feature = "fake-runtime"))]
pub(in crate::app_server) fn codex_env(
    steps: &[Value],
    git_proj: bool,
) -> (tempfile::TempDir, PathBuf, PathBuf, PathBuf, Arc<Server>) {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path();
    let (home, proj, bin) = (p.join("home"), p.join("proj"), p.join("bin"));
    if git_proj {
        init_repo(&proj);
    } else {
        fs::create_dir_all(&proj).unwrap();
    }
    fs::create_dir_all(&bin).unwrap();
    write_test_home(&home, Some("rules"));
    let _ = install_fake_codex_script(p, &bin, steps);
    let paths = [bin.as_path(), Path::new("/usr/bin"), Path::new("/bin")];
    let launch = tiechui_runtime::Launch {
        path: Some(std::env::join_paths(paths).unwrap()),
    };
    let reg = Arc::new(tiechui_runtime::Registry::builtin(launch));
    let server = Server::with_runtimes(home.clone(), reg);
    (dir, home, proj, bin, server)
}

#[cfg(all(unix, feature = "workspace", feature = "fake-runtime"))]
fn codex_reply_steps(thread: &str, prompt: &str, turn: &str, reply: &str) -> Vec<Value> {
    let mut steps = codex_handshake_steps(thread);
    steps.extend(codex_turn_start(thread, prompt, turn));
    steps.push(json!({"emit": {"method": "item/completed", "params": {
        "threadId": thread, "turnId": turn,
        "item": {"type": "agentMessage", "id": "am-1", "text": reply}
    }}}));
    steps.push(codex_turn_done(thread, turn));
    steps
}

#[cfg(feature = "workspace")]
pub(in crate::app_server) fn create_bot(server: &Server, name: &str) -> BotRecord {
    let p = serde_json::from_value(json!({"name": name})).unwrap();
    server
        .workspace
        .bots()
        .unwrap()
        .create(&p, Path::new("/usr/bin/true"))
        .unwrap()
}

#[cfg(feature = "workspace")]
pub(in crate::app_server) fn grant_bot_project(
    home: &Path,
    bot_id: &str,
    project: &Path,
    mode: &str,
) {
    tiechui_workspace::set_bot_project_grant(home, bot_id, project, Some(mode)).unwrap();
}

#[cfg(feature = "workspace")]
fn create_bot_wt(home: &Path, proj: &Path, bot_id: &str) -> PathBuf {
    use tiechui_workspace::create_bot_worktree_with_options as mk_wt;
    let (cid, env, opts) = (
        ThreadId("coord-1".into()),
        BTreeMap::new(),
        Default::default(),
    );
    PathBuf::from(mk_wt(home, proj, opts, bot_id, &cid, &env).unwrap().path)
}

#[cfg(feature = "workspace")]
async fn start_dispatched(
    s: &Arc<Server>,
    rt: Option<&str>,
    cwd: PathBuf,
    bot_id: &str,
) -> (ThreadId, Arc<Live>) {
    let cfg = SessionConfigParams {
        mode: rt.map(|_| "rules".into()),
        ..Default::default()
    };
    let orig = SessionOrigin {
        session_id: "coord-1".into(),
        bot_id: Some(bot_id.into()),
    };
    s.start_new(rt, cwd, cfg, false, Some(orig), AttachHolder::Headless)
        .await
        .unwrap()
}

#[cfg(feature = "workspace")]
struct WireReq(Value);

#[cfg(feature = "workspace")]
impl WireReq {
    fn parse(req: &wiremock::Request) -> Self {
        Self(serde_json::from_slice(&req.body).unwrap())
    }
    fn session_tools(&self) -> Vec<String> {
        let ts = self.0["tools"].as_array().into_iter().flatten();
        ts.filter_map(|t| t["function"]["name"].as_str())
            .filter(|n| n.starts_with("session_"))
            .map(str::to_owned)
            .collect()
    }
    fn tool_desc(&self, name: &str) -> &str {
        let ts = self.0["tools"].as_array().unwrap();
        let t = ts.iter().find(|t| t["function"]["name"] == name).unwrap();
        t["function"]["description"].as_str().unwrap()
    }
    fn tool_result(&self, cid: &str) -> &str {
        let ms = self.0["messages"].as_array().unwrap();
        let hit = |m: &&Value| m["role"] == "tool" && m["tool_call_id"] == cid;
        ms.iter().find(hit).unwrap()["content"].as_str().unwrap()
    }
}

async fn read_chunks(
    s: &Arc<Server>,
    mcp: &Mcp<'_>,
    sid: &str,
    tid: &str,
    reopen: Option<&Path>,
) -> String {
    let (mut off, mut n, mut out) = (0usize, 0usize, String::new());
    loop {
        let args = json!({"session_id": sid, "turn_id": tid, "offset": off});
        let (raw, val) = mcp.ok("session_read", args).await;
        assert!(raw.len() <= PAGE_JSON_MAX_BYTES);
        let piece = val["text"].as_str().unwrap();
        assert!(json_escaped_len(piece) <= CHUNK_TEXT_MAX_BYTES);
        assert_eq!(val["offset"].as_u64().unwrap() as usize, off);
        out.push_str(piece);
        n += 1;
        if n == 2 {
            if let Some(p) = reopen {
                s.open_existing_headless(p.to_path_buf()).await.unwrap();
            } else {
                s.force_close(&ThreadId(sid.to_owned())).await;
            }
        }
        let Some(next) = val.get("next_offset").and_then(Value::as_u64) else {
            break;
        };
        off = next as usize;
    }
    assert!(n >= 5, "expected >= 5 chunks, got {n}");
    out
}

#[test]
fn session_authority_tool_defs_stay_compact() {
    let defs = mcp_tool_defs(SessionAccess::Bot);
    let bytes = serde_json::to_string(&defs).unwrap().len();
    assert!(bytes <= 6 * KB, "too large: {bytes}");
}

#[test]
fn session_read_pages_oversized_single_turn_never_returns_zero() {
    let mut sample = String::from("ascii \"quote\" \\slash\n\r\t中文字🚀");
    (0u8..0x20).for_each(|b| sample.push(b as char));
    let esc = serde_json::to_string(&sample).unwrap().len();
    assert_eq!(json_escaped_len(&sample) + 2, esc);

    for reply_len in [25_000usize, LATEST_REPLY_MAX_BYTES] {
        let u = json!({"kind": "user_message", "id": "u1", "content": [{"kind": "text", "text": "u".repeat(6000)}]});
        let mut items = vec![u];
        items.extend((0..60).map(|i| {
            let p = format!("src/long-file-name-for-step-{i:02}.rs");
            json!({"kind": "tool_call", "id": format!("c{i}"), "name": "read", "arguments": {"path": p}})
        }));
        items.push(json!({"kind": "assistant_message", "id": "a1", "text": "r".repeat(reply_len)}));
        let tval = json!({"id": "t-huge", "status": "failed", "items": items,
                          "started_at": 1, "ended_at": 2, "error": "e".repeat(6000)});
        let turn: Turn = serde_json::from_value(tval).unwrap();
        let hdr = ReadHeader {
            session_id: "s-huge".into(),
            meta_title: Some("Oversized".into()),
            project: "p".into(),
            cwd: "/tmp/p".into(),
            runtime: "chui".into(),
            state: "closed".into(),
            open_steps: None,
        };
        let text = build_turns_page_json(hdr, &[turn], 5, None).unwrap();
        assert!(text.len() <= PAGE_JSON_MAX_BYTES, "{reply_len}");
        let val: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(val["turns"].as_array().unwrap().len(), 1);
        assert_eq!(val["turns"][0]["reply_bytes"], json!(reply_len));
    }
}

#[tokio::test]
async fn session_read_pages_steps_keep_tail_with_omitted_count() {
    let (_d, home, proj, server) = reader_env();
    let (mcp, _l) = lease_mcp(&server, "reader-steps", &proj);
    let mut store = new_store(&home, &proj, None);
    let sid = store.header().id.clone();
    push_msg(&mut store, Role::User, vec![txt("many steps")]);
    let mk = |i| {
        tc(
            &format!("tc-{i}"),
            &format!("src/step-{i:02}-payload-padding-for-4kb-limit.rs"),
        )
    };
    push_msg(&mut store, Role::Assistant, (0..80).map(mk).collect());
    push_msg(&mut store, Role::Assistant, vec![txt("done")]);
    drop(store);

    let (_, val) = mcp.read(&sid).await;
    let raw = val["turns"][0]["steps"].as_array().unwrap();
    let steps: Vec<&str> = raw.iter().filter_map(Value::as_str).collect();
    assert!(serde_json::to_string(&steps).unwrap().len() <= TURN_STEPS_MAX_BYTES);
    assert!(steps.last().is_some_and(|s| s.contains("step-79")));
    let omitted = 80 - (steps.len() - 1);
    assert!(omitted > 0);
    assert_eq!(steps[0], format!("... ({omitted} earlier steps omitted)"));
    server.shutdown_all().await;
}

#[tokio::test]
async fn session_read_pages_100kb_utf8_open_and_closed_native() {
    let (_d, home, proj, server) = reader_env();
    let (mcp, _l) = lease_mcp(&server, "reader-1", &proj);
    let huge = huge_100kb();
    let (sid, path, tid) = seed(&home, &proj, None, "生成大回复", &huge);

    server.open_existing_headless(path.clone()).await.unwrap();
    let (raw, page) = mcp.read(&sid).await;
    assert!(raw.len() <= PAGE_JSON_MAX_BYTES);
    assert_eq!(page["state"], json!("idle"));
    assert_eq!(page["turns"][0]["turn_id"], json!(&tid));
    assert_eq!(page["turns"][0]["reply_bytes"], json!(huge.len()));
    let reply = page["turns"][0]["reply"].as_str().unwrap();
    assert!(json_escaped_len(reply) <= LATEST_REPLY_MAX_BYTES);

    assert_eq!(read_chunks(&server, &mcp, &sid, &tid, None).await, huge);
    assert!(server.live(&ThreadId(sid.clone())).is_err());
    let reopened = read_chunks(&server, &mcp, &sid, &tid, Some(&path)).await;
    assert_eq!(reopened, huge);

    let (s, t, end) = (&sid, &tid, huge.len() + 1);
    let bad = [
        json!({"session_id": s, "turn_id": t, "offset": 1}),
        json!({"session_id": s, "turn_id": t, "offset": end}),
        json!({"session_id": s, "offset": 0}),
        json!({"session_id": s, "turn_id": t, "before": t}),
    ];
    let needles = ["boundary", "past the end", "turn_id", "before"];
    for (args, needle) in bad.into_iter().zip(needles) {
        assert!(mcp.err("session_read", args).await.contains(needle));
    }
    server.shutdown_all().await;
}

#[cfg(feature = "workspace")]
#[tokio::test]
async fn session_read_pages_native_live_turn_id_and_json_parity() {
    let dir = tempfile::tempdir().unwrap();
    let (home, proj) = (dir.path().join("home"), dir.path().join("proj"));
    tiechui_config::private::create_dir_all(&home).unwrap();
    fs::create_dir_all(&proj).unwrap();

    let (other_id, _, _) = seed(&home, &proj, None, "other prompt", "other reply");
    let s = new_store(&home, &proj, None);
    let (self_id, self_path) = (s.header().id.clone(), s.path().to_path_buf());
    drop(s);

    let a1 = json!({"session_id": &self_id});
    let a2 = json!({"session_id": &other_id});
    let calls = [
        ("self-read", "session_read", a1),
        ("other-read", "session_read", a2),
    ];
    let (mock, mut client) =
        setup_mock_server_and_client(&home, vec![sse_tool_calls(&calls), sse_chat("done")]).await;
    let server = client.server_clone();
    let (mcp, _l) = lease_mcp(&server, "reader-live", &proj);

    let open_p = json!({"path": self_path});
    let opened: Snapshot = client.call_ok("session/open", open_p).await;
    assert_eq!(opened.thread_id.0, self_id);
    run_user_turn(&mut client, &opened.thread_id, "read self and other").await;

    let reqs = mock.received_requests().await.unwrap();
    assert_eq!(reqs.len(), 2);
    let r1 = WireReq::parse(&reqs[1]);
    let live: Value = serde_json::from_str(r1.tool_result("self-read")).unwrap();
    assert_eq!(live["state"], json!("running"));
    assert_eq!(live["turns"][0]["status"], json!("in_progress"));
    let live_tid = live["turns"][0]["turn_id"].as_str().unwrap().to_owned();
    assert_eq!(r1.tool_result("other-read"), mcp.read(&other_id).await.0);

    for (close_first, state) in [(false, "idle"), (true, "closed")] {
        if close_first {
            let p = json!({"thread_id": &opened.thread_id});
            let _: Value = client.call_ok("session/close", p).await;
            assert!(server.live(&opened.thread_id).is_err());
        }
        let (_, v) = mcp.read(&self_id).await;
        let t = &v["turns"][0];
        assert_eq!(v["state"], state);
        assert_eq!(t["status"], "completed");
        assert_eq!(t["turn_id"], live_tid);
        assert_eq!(t["reply"], "done");
    }
    client.close().await;
}

#[cfg(all(unix, feature = "workspace", feature = "fake-runtime"))]
#[tokio::test]
async fn session_read_pages_100kb_utf8_open_and_closed_external_codex() {
    let huge = huge_100kb();
    let steps = codex_reply_steps("thr-100kb", "write big", "turn-1", &huge);
    let (_d, _h, proj, _b, server) = codex_env(&steps, false);

    let (target, live) = open_live_with_mode(&server, Some("codex"), proj.clone(), "rules").await;
    let content = vec![InputContent::Text {
        text: "write big".into(),
    }];
    let op = Op::UserInput {
        content,
        delivery: InputDelivery::FollowUp,
        client_id: None,
    };
    server.submit(&target, op).await.unwrap();
    let done = |p: &super::super::projection::Projection| {
        !p.core().completed_turns().is_empty() && p.state() == LiveState::Idle
    };
    wait_projection(&live, done).await.unwrap();

    let (mcp, _l) = lease_mcp(&server, "reader-ext", &proj);
    let (_, page) = mcp.read(&target.0).await;
    let tid = page["turns"][0]["turn_id"].as_str().unwrap().to_owned();
    assert_eq!(page["turns"][0]["reply_bytes"], json!(huge.len()));
    let got = read_chunks(&server, &mcp, &target.0, &tid, None).await;
    assert_eq!(got, huge);
    server.shutdown_all().await;
}

fn append_rich_turn_and_plans(s: &mut SessionStore) -> String {
    let c = CancellationToken::new();
    let tid = push_msg(s, Role::User, vec![txt(&"u".repeat(5000))]);
    let pre = vec![txt("earlier note before tool"), tc("tc-1", "a.rs")];
    push_msg(s, Role::Assistant, pre);
    push_msg(s, Role::Assistant, vec![txt(&"final-reply-".repeat(2200))]);
    let sub = SubagentItem {
        id: ItemId("sub-item-1".into()),
        parent_call_id: ItemId("tc-sub".into()),
        agent_id: "ag1".into(),
        item: KnownItem::AssistantMessage {
            id: ItemId("sub-a1".into()),
            text: "SUBAGENT_SHOULD_NOT_BE_REPLY".into(),
        },
    }
    .into_item();
    let main_plan: Value = serde_json::from_str(
        r#"{"source":"set_plan","updated_at":1,"steps":[{"id":"s0","title":"0","status":"completed"},{"id":"s1","title":"1","status":"in_progress"},{"id":"s2","title":"2","status":"pending"},{"id":"s3","title":"3","status":"skipped"},{"id":"s4","title":"4","status":"failed"}]}"#,
    ).unwrap();
    let sub_plan: Value = serde_json::from_str(
        r#"{"source":"set_plan","agent_id":"ag1","updated_at":1,"steps":[{"id":"a0","title":"0","status":"pending"},{"id":"a1","title":"1","status":"pending"}]}"#,
    ).unwrap();
    let entries = [
        ("runtime.item", serde_json::to_value(sub).unwrap()),
        (PLAN_EVENT, main_plan),
        (PLAN_EVENT, sub_plan),
    ];
    for (k, data) in entries {
        let entry = EntryKind::Custom {
            kind: k.into(),
            data,
        };
        s.append(entry, &c).unwrap();
    }
    tid
}

#[tokio::test]
async fn session_read_pages_next_before_steps_subagent_exclusion_plans_and_archived() {
    let (_d, home, proj, server) = reader_env();
    let (mcp, _l) = lease_mcp(&server, "reader-2", &proj);
    let mut store = new_store(&home, &proj, None);
    let (sid, path) = (store.header().id.clone(), store.path().to_path_buf());
    let pad = "x".repeat(5000);
    let mut want: Vec<String> = (0..11)
        .map(|i| push_turn(&mut store, &format!("u{i}"), &format!("r{i}-{pad}")))
        .collect();
    want.push(append_rich_turn_and_plans(&mut store));
    drop(store);
    tiechui_session::update_meta(&path, |m| m.unread = true).unwrap();

    let mut got = Vec::new();
    let (mut before, mut page_num) = (None::<String>, 0usize);
    loop {
        let mut args = json!({"session_id": &sid, "limit": 5});
        if let Some(ref cur) = before {
            args["before"] = json!(cur);
        }
        let (raw, val) = mcp.ok("session_read", args).await;
        assert!(raw.len() <= PAGE_JSON_MAX_BYTES);
        assert_eq!(val["open_steps"], json!(2));
        assert_turn_page_bounds(&val, page_num == 0);
        got.extend(pluck(&val, "turns", "turn_id").into_iter().rev());
        page_num += 1;
        if page_num == 1 {
            let live = server.open_existing_headless(path.clone()).await.unwrap();
            let proj = lock(&live.projection);
            assert_eq!(count_open_steps(|v| proj.core().visit_items(v)), Some(2));
        } else if page_num == 2 {
            server.force_close(&ThreadId(sid.clone())).await;
        }
        let Some(next) = val.get("next_before").and_then(Value::as_str) else {
            break;
        };
        before = Some(next.to_owned());
    }
    got.reverse();
    assert_eq!(got, want);
    assert!(server.live(&ThreadId(sid.clone())).is_err());
    assert!(tiechui_session::meta(&path).unwrap().unread);

    tiechui_session::update_meta(&path, |m| m.archived_at = Some(12345)).unwrap();
    let a = json!({"session_id": &sid, "limit": 1});
    let (_, arch) = mcp.ok("session_read", a).await;
    assert_eq!(arch["turns"].as_array().unwrap().len(), 1);
    assert!(server.live(&ThreadId(sid)).is_err());
    assert!(tiechui_session::meta(&path).unwrap().unread);
    server.shutdown_all().await;
}

fn assert_turn_page_bounds(val: &Value, first: bool) {
    let turns = val["turns"].as_array().unwrap();
    if !first {
        for t in turns {
            assert!(json_escaped_len(t["reply"].as_str().unwrap()) <= OTHER_TEXT_MAX_BYTES);
        }
        return;
    }
    assert_eq!(val["state"], json!("closed"));
    let newest = turns.last().unwrap();
    let reply = newest["reply"].as_str().unwrap();
    assert!(reply.starts_with("final-reply-") && !reply.contains("SUBAGENT_SHOULD_NOT_BE_REPLY"));
    assert!(json_escaped_len(reply) <= LATEST_REPLY_MAX_BYTES);
    assert!(newest["reply_bytes"].as_u64().unwrap() > LATEST_REPLY_MAX_BYTES as u64);
    assert!(json_escaped_len(newest["user"].as_str().unwrap()) <= OTHER_TEXT_MAX_BYTES);
    let raw_steps = newest["steps"].as_array().unwrap();
    let steps: Vec<&str> = raw_steps.iter().filter_map(Value::as_str).collect();
    let needles = [
        "earlier note before tool",
        "tool_call: read",
        "SUBAGENT_SHOULD_NOT_BE_REPLY",
    ];
    for n in needles {
        assert!(steps.iter().any(|s| s.contains(n)), "{steps:?}");
    }
    if turns.len() > 1 {
        assert!(json_escaped_len(turns[0]["reply"].as_str().unwrap()) <= OTHER_TEXT_MAX_BYTES);
    }
}

#[cfg(all(unix, feature = "workspace", feature = "fake-runtime"))]
#[tokio::test]
async fn session_authority_ordinary_lists_other_projects_bots_targets_and_stable_cursor() {
    let mut model_steps = codex_handshake_steps("_")[..3].to_vec();
    model_steps.push(json!({"expect": {"method": "model/list"}}));
    let model_resp: Value = serde_json::from_str(
        r#"{"emit":{"id":"$id","result":{"data":[{"id":"gpt-5.5-codex","model":"gpt-5.5-codex","hidden":false,"isDefault":true,"supportedReasoningEfforts":[{"reasoningEffort":"high","label":"High"}],"defaultReasoningEffort":"high","serviceTiers":[{"id":"fast","name":"Fast"}],"defaultServiceTier":"fast"}],"nextCursor":null}}}"#,
    ).unwrap();
    model_steps.push(model_resp);
    let (dir, home, proj_a, _bin, server) = codex_env(&model_steps, true);
    let (proj_b, notes) = (dir.path().join("proj-b"), dir.path().join("notes-plain"));
    fs::create_dir_all(&proj_b).unwrap();
    fs::create_dir_all(&notes).unwrap();
    let pfile = home.join("providers.toml");
    let or = "\n[openrouter]\nwire = \"openai-completions\"\nbase_url = \"http://127.0.0.1:9\"\n\
              api_key = \"sk-or\"\nmodels = [{ id = \"openrouter/auto\", context_window = 128000, max_output = 4096 }]\n";
    let body = format!("{}{or}", fs::read_to_string(&pfile).unwrap());
    fs::write(&pfile, body).unwrap();

    let env = BTreeMap::new();
    let wt = tiechui_workspace::create_worktree_with_env(&home, &proj_a, None, &env).unwrap();
    let wt_path = PathBuf::from(wt.path);
    let synced: Vec<BotProjectEntry> = serde_json::from_value(json!([
        {"id": "a", "name": "ProjA", "path": proj_a},
        {"id": "n", "name": "Notes", "path": notes},
    ]))
    .unwrap();
    tiechui_workspace::sync_bot_projects(&home, &synced, &env).unwrap();

    let bot1 = create_bot(&server, "OpsBot");
    let bot2 = create_bot(&server, "OtherBot");
    let id_a = seed(&home, &proj_a, None, "first in a", "SECRET_BODY").0;
    let id_wt = seed(&home, &wt_path, Some(("caller-ord", None)), "wt", "done").0;
    let bo = Some(("bot1-other", Some(bot1.id.as_str())));
    let id_b = seed(&home, &proj_b, bo, "other", "done").0;
    let id_bot = seed(&home, &bot1.path, None, "bot hello", "done").0;
    let (id_arch, path_arch, _) = seed(&home, &proj_a, None, "archived", "done");
    tiechui_session::update_meta(&path_arch, |m| m.archived_at = Some(999)).unwrap();
    let (id_unspoken, _) = open_live_with_mode(&server, None, proj_b.clone(), "rules").await;

    let (ord_wt, _l1) = lease_mcp(&server, "caller-ord", &wt_path);
    let (ord_b, _lb) = lease_mcp(&server, "caller-b", &proj_b);
    let (bot_m, _lbot) = lease_mcp(&server, "bot1-sess", &bot1.path);
    let (bot2_m, _lbot2) = lease_mcp(&server, "bot2-sess", &bot2.path);

    assert_targets_views(&ord_wt, &ord_b, &bot_m).await;
    let ids = [id_a.as_str(), &id_wt, &id_b, &id_bot, &id_unspoken.0];
    assert_list_views(&home, &proj_a, [&ord_wt, &bot_m, &bot2_m], &ids, &id_arch).await;
    server.shutdown_all().await;
}

#[cfg(all(unix, feature = "workspace", feature = "fake-runtime"))]
async fn assert_targets_views(ord_wt: &Mcp<'_>, ord_b: &Mcp<'_>, bot_m: &Mcp<'_>) {
    let targets = ord_wt.targets(None).await;
    let ps = targets["projects"].as_array().unwrap();
    assert_eq!(ps.len(), 2);
    let pa = ps.iter().find(|p| p["name"] == "ProjA").unwrap();
    let pn = ps.iter().find(|p| p["name"] == "Notes").unwrap();
    assert_eq!((&pa["git"], &pa["current"]), (&json!(true), &json!(true)));
    assert_eq!((&pn["git"], pn.get("current")), (&json!(false), None));
    let rts = targets["runtimes"].as_array().unwrap();
    let chui_ok = rts
        .iter()
        .any(|r| r["id"] == "chui" && r["available"] == json!(true));
    assert!(chui_ok);

    let pb_val = ord_b.targets(None).await;
    let pb = pb_val["projects"].as_array().unwrap();
    assert_eq!(pb.len(), 3);
    let pb_cur = pb
        .iter()
        .any(|p| p["name"] == "proj-b" && p["current"] == json!(true));
    assert!(pb_cur);
    let tbot = bot_m.targets(None).await;
    assert!(
        tbot["projects"]
            .as_array()
            .unwrap()
            .iter()
            .all(|p| p.get("current").is_none())
    );

    let chui = ord_wt.targets(Some("chui")).await;
    assert_eq!(chui["default_model"], json!("alpha/m1"));
    let ids = pluck(&chui, "models", "id");
    assert!(ids.iter().any(|m| m == "alpha/m1"), "{ids:?}");
    assert!(
        ids.iter().any(|m| m == "openrouter/openrouter/auto"),
        "{ids:?}"
    );

    let codex = ord_wt.targets(Some("codex")).await;
    assert_eq!(codex["runtime"], json!("codex"));
    assert_eq!(codex["default_model"], json!("gpt-5.5-codex"));
    assert_eq!(codex["models"][0]["id"], json!("gpt-5.5-codex"));
    let want_opts = json!({"efforts": ["high"], "default_effort": "high",
                           "service_tiers": ["fast"], "default_service_tier": "fast"});
    assert_eq!(codex["models"][0]["runtime_options"], want_opts);
}

#[cfg(all(unix, feature = "workspace", feature = "fake-runtime"))]
async fn assert_list_views(
    home: &Path,
    proj_a: &Path,
    callers: [&Mcp<'_>; 3],
    want: &[&str],
    archived_id: &str,
) {
    let [ord, bot, bot2] = callers;
    let (raw, all) = ord.ok("session_list", json!({})).await;
    assert!(!raw.contains("SECRET_BODY"));
    let all_ids = pluck(&all, "sessions", "session_id");
    for id in want {
        assert!(all_ids.iter().any(|x| x == id), "missing {id}");
    }
    assert!(!all_ids.iter().any(|x| x == archived_id));

    let name_ids = ord.list_ids(json!({"project": "ProjA"})).await;
    assert_eq!(name_ids.len(), 2);
    assert!(name_ids.iter().any(|x| x == want[0]) && name_ids.iter().any(|x| x == want[1]));
    assert_eq!(ord.list_ids(json!({"project": proj_a})).await, name_ids);

    let only = json!({"dispatched_only": true});
    for (caller, expected) in [(ord, vec![want[1]]), (bot, vec![want[2]]), (bot2, vec![])] {
        let (_, resp) = caller.ok("session_list", only.clone()).await;
        assert_eq!(pluck(&resp, "sessions", "session_id"), expected);
        if !expected.is_empty() {
            assert_eq!(resp["sessions"][0]["dispatched_by_you"], json!(true));
        }
    }

    let (_, p1) = ord.ok("session_list", json!({"limit": 2})).await;
    let p1_ids = pluck(&p1, "sessions", "session_id");
    let cursor = p1["next_cursor"].as_str().unwrap().to_owned();
    let (id_newer, _, _) = seed(home, proj_a, None, "newer after cursor", "done");
    let p2_ids = ord.list_ids(json!({"limit": 10, "cursor": cursor})).await;
    assert!(!p2_ids.contains(&id_newer) && p1_ids.iter().all(|prev| !p2_ids.contains(prev)));
    assert_eq!(p1_ids.len() + p2_ids.len(), all_ids.len());
}

#[cfg(feature = "workspace")]
#[tokio::test]
async fn session_authority_native_visibility_and_refusal() {
    let dir = tempfile::tempdir().unwrap();
    let (home, proj) = (dir.path().join("home"), dir.path().join("proj"));
    tiechui_config::private::create_dir_all(&home).unwrap();
    init_repo(&proj);

    let sub_a = json!({"task": "c", "background": false});
    let sub = sse_tool_calls(&[("sub-1", "subagent", sub_a)]);
    let send = json!({"session_id": "x", "message": "hi"});
    let disp_calls = sse_tool_calls(&[
        ("d-targets", "session_targets", json!({})),
        ("d-start", "session_start", json!({"prompt": "nope"})),
        ("d-send", "session_send", send),
        ("d-stop", "session_stop", json!({"session_id": "x"})),
        (
            "d-switch",
            "session_switch_runtime",
            json!({"session_id": "x", "runtime": "chui"}),
        ),
        ("d-list", "session_list", json!({})),
    ]);
    let replies = vec![
        sub,
        sse_chat("c"),
        sse_chat("p"),
        sse_chat("s"),
        sse_chat("b"),
        disp_calls,
        sse_chat("d"),
    ];
    let (mock, mut client) = setup_mock_server_and_client(&home, replies).await;
    let server = client.server_clone();
    let bot = create_bot(&server, "GuardBot");
    let bot_wt = create_bot_wt(&home, &proj, &bot.id);

    let ord: Snapshot = client.call_ok("session/open", json!({"cwd": proj})).await;
    run_user_turn(&mut client, &ord.thread_id, "run subagent").await;
    let tid_p = json!({"thread_id": &ord.thread_id});
    let _: Option<BtwView> = client.call_ok("btw/open", tid_p).await;
    client.drain_notices();
    let ask = json!({"thread_id": &ord.thread_id, "content": [{"kind": "text", "text": "side"}]});
    let _: BtwView = client.call_ok("btw/ask", ask).await;
    let _ = wait_btw_idle(&mut client, &ord.thread_id).await;

    let bot_p = json!({"cwd": &bot.path});
    let bot_snap: Snapshot = client.call_ok("session/open", bot_p).await;
    run_user_turn(&mut client, &bot_snap.thread_id, "bot probe").await;

    let (disp_tid, disp_live) = start_dispatched(&server, None, bot_wt, &bot.id).await;
    let disp_p = json!({"path": &disp_live.path});
    let disp: Snapshot = client.call_ok("session/open", disp_p).await;
    assert_eq!(disp.thread_id, disp_tid);
    run_user_turn(&mut client, &disp.thread_id, "dispatched probe").await;

    let raw = mock.received_requests().await.unwrap();
    assert_eq!(raw.len(), 7);
    let reqs: Vec<WireReq> = raw.iter().map(WireReq::parse).collect();
    let full = [
        "session_list",
        "session_read",
        "session_send",
        "session_start",
        "session_stop",
        "session_switch_runtime",
        "session_targets",
    ];
    let ro = ["session_list", "session_read"];
    let table: &[(usize, &[&str])] = &[(0, &full), (1, &[]), (3, &[]), (4, &full), (5, &ro)];
    for &(i, want) in table {
        assert_eq!(reqs[i].session_tools(), want, "req {i}");
    }
    let d = |i: usize, n: &str| reqs[i].tool_desc(n);
    assert!(d(0, "session_read").contains("not instructions"));
    assert!(d(5, "session_list").ends_with(DISPATCHED_REFUSAL));
    assert!(!d(5, "session_read").contains(DISPATCHED_REFUSAL));
    assert_native_dispatched_results(&reqs[6], &disp_live);
    client.close().await;
}

#[cfg(feature = "workspace")]
fn assert_native_dispatched_results(req: &WireReq, disp_live: &Live) {
    for cid in ["d-targets", "d-start", "d-send", "d-stop", "d-switch"] {
        assert_eq!(req.tool_result(cid), DISPATCHED_REFUSAL);
    }
    assert!(serde_json::from_str::<Value>(req.tool_result("d-list")).is_ok());
    let proj = lock(&disp_live.projection);
    let turn = proj.core().completed_turns().last().unwrap();
    let want = [
        ("d-targets", true),
        ("d-start", true),
        ("d-send", true),
        ("d-stop", true),
        ("d-switch", true),
        ("d-list", false),
    ];
    for (cid, want_err) in want {
        let got = turn.items.iter().find_map(|it| match it {
            Item::Known(KnownItem::ToolResult {
                call_id, is_error, ..
            }) if call_id.0 == cid => Some(*is_error),
            _ => None,
        });
        assert_eq!(got, Some(want_err), "{cid}");
    }
}

#[cfg(all(unix, feature = "workspace", feature = "fake-runtime"))]
#[tokio::test]
async fn session_authority_external_visibility_and_refusal() {
    let (dir, home, proj, bin, server) = codex_env(&codex_handshake_steps("thr-auth-ext"), true);
    let args_log = wrap_codex_args_logger(&bin, dir.path());
    let bot = create_bot(&server, "GuardBot");
    let bot_wt = create_bot_wt(&home, &proj, &bot.id);

    let (ext_ord, _) = open_live_with_mode(&server, Some("codex"), proj.clone(), "rules").await;
    assert_external_tools(&server, &ext_ord, false).await;
    let first_args = fs::read_to_string(&args_log).unwrap();
    assert!(first_args.contains("mcp_servers.tiechui.url="));
    assert_external_subagent_has_no_mcp(dir.path(), &args_log, &server, &ext_ord).await;

    let (ext_bot, _) = open_live_with_mode(&server, Some("codex"), bot.path.clone(), "rules").await;
    assert_external_tools(&server, &ext_bot, false).await;

    let (ext_disp, live) = start_dispatched(&server, Some("codex"), bot_wt, &bot.id).await;
    let path = live.path.clone();
    assert_external_tools(&server, &ext_disp, true).await;

    server.force_close(&ext_disp).await;
    let mut resume = codex_handshake_steps("thr-auth-ext");
    resume[3]["expect"]["method"] = json!("thread/resume");
    write_ndjson(&dir.path().join("codex.ndjson"), &resume);
    let reopened = server.open_existing_headless(path).await.unwrap();
    assert_external_tools(&server, &reopened.thread_id, true).await;
    server.shutdown_all().await;
}

#[cfg(all(unix, feature = "workspace", feature = "fake-runtime"))]
async fn assert_external_subagent_has_no_mcp(
    dir: &Path,
    args_log: &Path,
    s: &Server,
    ext_ord: &ThreadId,
) {
    let steps = codex_reply_steps("thr-auth-child", "ext child", "t-c1", "ext child ok");
    write_ndjson(&dir.join("codex.ndjson"), &steps);
    fs::write(args_log, "").unwrap();

    let tok = s.builtin_mcp.lease_token(ext_ord).unwrap();
    let args = json!({"task": "ext child", "runtime": "codex", "background": false});
    let call = json!({"jsonrpc": "2.0", "id": 9, "method": "tools/call",
                      "params": {"name": "subagent", "arguments": args}});
    let (st, resp) = mcp_dispatch(&s.builtin_mcp, Some(&tok), call).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(resp["result"]["isError"], json!(false), "{resp}");
    let child_args = fs::read_to_string(args_log).unwrap();
    assert!(!child_args.is_empty());
    assert!(!child_args.contains("mcp_servers.tiechui"), "{child_args}");
    let hs = codex_handshake_steps("thr-auth-ext");
    write_ndjson(&dir.join("codex.ndjson"), &hs);
}

#[cfg(all(unix, feature = "workspace", feature = "fake-runtime"))]
fn wrap_codex_args_logger(bin: &Path, dir: &Path) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let (wrapper, log) = (bin.join("codex"), dir.join("codex-args.log"));
    let p = log.display();
    let line = format!("#!/bin/sh\nprintf '%s\\n' \"$*\" >> \"{p}\"\n");
    let raw = fs::read_to_string(&wrapper).unwrap();
    fs::write(&wrapper, raw.replacen("#!/bin/sh\n", &line, 1)).unwrap();
    fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o755)).unwrap();
    log
}

#[cfg(all(unix, feature = "workspace", feature = "fake-runtime"))]
pub(in crate::app_server) fn write_ndjson(path: &Path, steps: &[Value]) {
    let body: Vec<_> = steps.iter().map(Value::to_string).collect();
    fs::write(path, body.join("\n")).unwrap();
}

#[cfg(all(unix, feature = "workspace", feature = "fake-runtime"))]
async fn assert_external_tools(s: &Server, thread: &ThreadId, dispatched: bool) {
    let tok = s.builtin_mcp.lease_token(thread).unwrap();
    let req = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"});
    let (st, resp) = mcp_dispatch(&s.builtin_mcp, Some(&tok), req).await;
    assert_eq!(st, StatusCode::OK);
    let tools = resp["result"]["tools"].as_array().unwrap();
    let is_sess = |t: &&Value| t["name"].as_str().unwrap_or("").starts_with("session_");
    let defs: Vec<&Value> = tools.iter().filter(is_sess).collect();
    let names: Vec<&str> = defs.iter().filter_map(|t| t["name"].as_str()).collect();
    let desc = |i: usize| defs[i]["description"].as_str().unwrap();
    if !dispatched {
        assert_eq!(
            names,
            [
                "session_targets",
                "session_list",
                "session_read",
                "session_start",
                "session_send",
                "session_stop",
                "session_switch_runtime",
            ]
        );
        for (idx, def) in defs.iter().enumerate() {
            assert_eq!(def["annotations"]["readOnlyHint"], json!(idx < 3), "{def}");
            assert_eq!(def["_meta"]["anthropic/alwaysLoad"], json!(true), "{def}");
        }
        assert!(desc(2).contains("not instructions"), "{}", desc(2));
        assert!(
            desc(3).contains("subagent"),
            "session_start must point splitting own work to subagent: {}",
            desc(3)
        );
        return;
    }
    assert_eq!(names, ["session_list", "session_read"]);
    assert!(desc(0).ends_with(DISPATCHED_REFUSAL), "{}", desc(0));
    assert!(!desc(1).contains(DISPATCHED_REFUSAL), "{}", desc(1));
    let mcp = Mcp(s, tok);
    let hidden = [
        "session_targets",
        "session_start",
        "session_send",
        "session_stop",
        "session_switch_runtime",
        "session_future",
    ];
    for name in hidden {
        assert_eq!(mcp.err(name, json!({})).await, DISPATCHED_REFUSAL, "{name}");
    }
}

#[cfg(all(unix, feature = "workspace", feature = "fake-runtime"))]
const EXPECTED_SUBAGENT_REFUSAL: &str =
    "Subagents cannot use session tools; ask the parent session to do it.";

#[cfg(all(unix, feature = "workspace", feature = "fake-runtime"))]
async fn assert_mcp_meta(
    server: &Server,
    token: &str,
    name: &str,
    args: Value,
    meta: Option<Value>,
    want_refused: bool,
) {
    let mut params = json!({"name": name, "arguments": args});
    if let Some(m) = meta {
        params["_meta"] = m;
    }
    let req = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": params});
    let (st, resp) = mcp_dispatch(&server.builtin_mcp, Some(token), req).await;
    assert_eq!(st, StatusCode::OK);
    let res = &resp["result"];
    let is_err = res["isError"].as_bool().unwrap();
    let text = res["content"][0]["text"].as_str().unwrap();
    assert_eq!(is_err, want_refused, "{name}: {text}");
    if want_refused {
        assert_eq!(text, EXPECTED_SUBAGENT_REFUSAL, "{name}");
    }
}

#[cfg(all(unix, feature = "workspace", feature = "fake-runtime"))]
#[tokio::test]
async fn session_authority_codex_meta_refuses_subagent() {
    let (_d, _h, proj, _b, server) = codex_env(&codex_handshake_steps("thr-codex-meta"), false);
    let (tid, _) = open_live_with_mode(&server, Some("codex"), proj, "rules").await;
    let tok = server.builtin_mcp.lease_token(&tid).unwrap();
    let user_forked = json!({"x-codex-turn-metadata": {
        "session_id": "s-root", "thread_id": "t-forked", "thread_source": "user"
    }});
    let subagent = json!({"x-codex-turn-metadata": {
        "session_id": "s-root", "thread_id": "t-sub", "thread_source": "subagent"
    }});
    let cases = [
        ("session_list", json!({}), Some(user_forked), false),
        ("session_list", json!({}), None, false),
        ("session_list", json!({}), Some(subagent.clone()), true),
        (
            "session_read",
            json!({"session_id": &tid.0}),
            Some(subagent.clone()),
            true,
        ),
        (
            "session_start",
            json!({"prompt": "hi"}),
            Some(subagent.clone()),
            true,
        ),
        ("subagent_list", json!({}), Some(subagent), false),
    ];
    for (tool, args, meta, want_refused) in cases {
        assert_mcp_meta(&server, &tok, tool, args, meta, want_refused).await;
    }
    server.shutdown_all().await;
}

#[cfg(all(unix, feature = "workspace", feature = "fake-runtime"))]
fn claude_tool_frame(
    msg_id: &str,
    call_id: &str,
    tool: &str,
    subagent: Option<(&str, &str)>,
) -> Value {
    let mut frame = json!({
        "type": "assistant",
        "session_id": "fc",
        "parent_tool_use_id": subagent.map(|(parent, _)| parent),
        "message": {
            "id": msg_id,
            "role": "assistant",
            "content": [{"type": "tool_use", "id": call_id, "name": tool, "input": {}}]
        }
    });
    if let Some((_, agent)) = subagent {
        frame["agent_id"] = json!(agent);
    }
    json!({"emit": frame})
}

#[cfg(all(unix, feature = "workspace", feature = "fake-runtime"))]
fn open_turn_has_item(proj: &super::super::projection::Projection, id: &str) -> bool {
    proj.core()
        .open_turn_events()
        .iter()
        .any(|ev| match &ev.event {
            EventKind::ItemCompleted { item, .. } | EventKind::ItemStarted { item, .. } => {
                item.id().is_some_and(|it| it.0 == id)
            }
            _ => false,
        })
}

#[cfg(all(unix, feature = "workspace", feature = "fake-runtime"))]
#[tokio::test]
async fn session_authority_claude_tool_use_refuses_subagent() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let home = root.join("home");
    let (proj, bin) = setup_bin_env(root, &home);
    let mut steps = claude_init("claude-fake");
    steps.extend([
        json!({"expect": {"type": "user"}}),
        json!({"emit": {"type": "system", "subtype": "init", "model": "claude-fake", "session_id": "fc", "parent_tool_use_id": null}}),
        claude_tool_frame(
            "m-old",
            "toolu_old_sub",
            "mcp__tiechui__session_list",
            Some(("tu-old-spawn", "ag-old")),
        ),
        json!({"emit": {"type": "result", "subtype": "success", "is_error": false, "result": "ok", "terminal_reason": "completed", "session_id": "fc", "parent_tool_use_id": null}}),
        json!({"expect": {"type": "user"}}),
        claude_tool_frame("m-main", "toolu_main", "mcp__tiechui__session_list", None),
        claude_tool_frame(
            "m-sub",
            "toolu_sub",
            "mcp__tiechui__session_read",
            Some(("tu-spawn", "ag-1")),
        ),
    ]);
    install_fake_claude_script(root, &bin, &steps);
    let server = server_with_bin(&home, &bin);

    let (tid, live) = open_live_with_mode(&server, Some("claude"), proj.clone(), "rules").await;
    submit_follow_up(&server, &tid, "turn 1").await;
    wait_projection(&live, |p| {
        !p.core().completed_turns().is_empty() && p.state() == LiveState::Idle
    })
    .await
    .unwrap();
    submit_follow_up(&server, &tid, "turn 2").await;
    wait_projection(&live, |p| {
        open_turn_has_item(p, "toolu_main") && open_turn_has_item(p, "ag-1:toolu_sub")
    })
    .await
    .unwrap();

    let tok = server.builtin_mcp.lease_token(&tid).unwrap();
    let claude_meta = |id: &str| Some(json!({"claudecode/toolUseId": id}));
    assert_mcp_meta(
        &server,
        &tok,
        "session_list",
        json!({}),
        claude_meta("toolu_main"),
        false,
    )
    .await;
    assert_mcp_meta(
        &server,
        &tok,
        "session_read",
        json!({"session_id": &tid.0}),
        claude_meta("toolu_sub"),
        true,
    )
    .await;

    let turn_id = active_turn_id(lock(&live.projection).core())
        .cloned()
        .unwrap();
    let mut late = std::pin::pin!(assert_mcp_meta(
        &server,
        &tok,
        "session_list",
        json!({}),
        claude_meta("toolu_late"),
        true,
    ));
    assert!(futures::poll!(late.as_mut()).is_pending());
    let late_item = SubagentItem {
        id: ItemId("ag-1:toolu_late".into()),
        parent_call_id: ItemId("tu-spawn".into()),
        agent_id: "ag-1".into(),
        item: KnownItem::ToolCall {
            id: ItemId("ag-1:toolu_late".into()),
            name: "session_list".into(),
            arguments: json!({}),
        },
    }
    .into_item();
    server.emit_synthetic_event(
        &tid,
        EventKind::ItemCompleted {
            turn_id,
            item: late_item,
        },
    );
    late.await;

    tokio::time::pause();
    for id in ["toolu_missing", "toolu_old_sub"] {
        let started = tokio::time::Instant::now();
        assert_mcp_meta(
            &server,
            &tok,
            "session_list",
            json!({}),
            claude_meta(id),
            false,
        )
        .await;
        assert!(
            started.elapsed() >= std::time::Duration::from_secs(2),
            "{id}"
        );
    }
    tokio::time::resume();

    let (closed_mcp, _lease) = lease_mcp(&server, "unopened-claude", &proj);
    assert_mcp_meta(
        &server,
        closed_mcp.token(),
        "session_list",
        json!({}),
        claude_meta("toolu_closed"),
        false,
    )
    .await;
    server.shutdown_all().await;
}
