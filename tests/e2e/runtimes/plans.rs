use serde_json::{Value, json};
use tiechui_protocol::app::Snapshot;
use tiechui_protocol::{Event, EventKind, Item, KnownItem, PLAN_EVENT, Turn, TurnStatus};
use wiremock::{Mock, MockServer, ResponseTemplate, matchers::method};

use super::{Client, Fixture, is_completed, snapshot, user_input};
use crate::runtime_e2e::{
    CLAUDE, CODEX, RuntimeFixture, assert_script_followed, emit, expect, open,
};

#[path = "../support/fake_agy.rs"]
mod fake_agy;

const TITLES: [&str; 6] = ["Read", "Build", "Check", "Check", "Review", "Report"];

fn six_steps(done: usize, label: &str) -> Vec<Value> {
    TITLES
        .iter()
        .enumerate()
        .map(|(i, title)| {
            let status = match i.cmp(&done) {
                std::cmp::Ordering::Less => "completed",
                std::cmp::Ordering::Equal => "in_progress",
                std::cmp::Ordering::Greater => "pending",
            };
            json!({(label): title, "status":status})
        })
        .collect()
}

fn extensions(events: &[Event]) -> Vec<Value> {
    events
        .iter()
        .filter_map(|event| match &event.event {
            EventKind::Extension { name, data } if name == PLAN_EVENT => Some(data.clone()),
            _ => None,
        })
        .collect()
}

fn history(turns: &[Turn]) -> Vec<Value> {
    turns
        .iter()
        .flat_map(|turn| &turn.items)
        .filter_map(|item| match item {
            Item::Custom { kind, payload } if kind == PLAN_EVENT => {
                assert!(item.id().is_some());
                Some(payload["data"].clone())
            }
            _ => None,
        })
        .collect()
}

fn assert_progress(plans: &[Value], source: &str) {
    assert_eq!(plans.len(), 3, "{plans:#?}");
    for (plan, expected) in plans.iter().zip([
        [
            "in_progress",
            "pending",
            "pending",
            "pending",
            "pending",
            "pending",
        ],
        [
            "completed",
            "completed",
            "in_progress",
            "pending",
            "pending",
            "pending",
        ],
        ["completed"; 6],
    ]) {
        assert_eq!(plan["source"], source);
        assert!(plan.get("agent_id").is_none());
        assert!(plan["updated_at"].as_i64().unwrap() > 0);
        let steps = plan["steps"].as_array().unwrap();
        assert_eq!(steps.len(), 6);
        for (index, step) in steps.iter().enumerate() {
            assert_eq!(step["id"], ["p1", "p2", "p3", "p4", "p5", "p6"][index]);
            assert_eq!(step["title"], TITLES[index]);
            assert_eq!(step["status"], expected[index]);
        }
    }
}

async fn run_plan_turn(client: &mut Client, opened: &Snapshot) -> Vec<Value> {
    client
        .ok(
            "session/submit",
            json!({"thread_id":opened.thread_id, "op":user_input("work")}),
        )
        .await;
    let events: Vec<_> = client
        .until(is_completed)
        .await
        .into_iter()
        .map(|e| e.event)
        .collect();
    let EventKind::TurnCompleted { turn } = &events.last().unwrap().event else {
        unreachable!()
    };
    assert_eq!(turn.status, TurnStatus::Completed, "{events:?}");
    let plans = extensions(&events);
    assert!(
        !events.iter().any(|event| matches!(&event.event,
            EventKind::ItemStarted {item:Item::Known(KnownItem::ToolCall { name, .. }), ..} |
            EventKind::ItemCompleted {item:Item::Known(KnownItem::ToolCall { name, .. }), ..}
            if name == "plan" || name == "update_steps" || name == "tool"
        )),
        "plan updates must not create tool cards"
    );
    assert_eq!(
        history(std::slice::from_ref(turn)),
        plans,
        "live turn history"
    );
    let delta = snapshot(client.ok("session/open", json!({
        "path": opened.path, "resume_token": opened.resume_token, "since_seq": opened.seq
    })).await);
    assert_eq!(delta.mode, Some(tiechui_protocol::app::ResumeMode::Delta));
    assert_eq!(extensions(&delta.events), plans, "incremental replay");
    plans
}

async fn check_snapshots(
    mut client: Client,
    opened: &Snapshot,
    changes: &[Value],
    active: &[Value],
) {
    let current = snapshot(
        client
            .ok("session/snapshot", json!({"thread_id":opened.thread_id}))
            .await,
    );
    client
        .ok("session/close", json!({"thread_id":opened.thread_id}))
        .await;
    let reopened = snapshot(client.ok("session/open", json!({"path":opened.path})).await);
    for snap in [current, reopened] {
        let EventKind::ThreadStarted { thread, .. } = &snap.events[0].event else {
            unreachable!()
        };
        assert_eq!(history(&thread.turns), changes, "snapshot history");
        assert_eq!(extensions(&snap.events), active, "active plans");
    }
    assert!(client.finish().await.success());
}

#[tokio::test]
async fn native_set_plan_keeps_each_distinct_update_in_a_batch() {
    let fixture = Fixture::new();
    let server = MockServer::start().await;
    let config = fixture.home.join("providers.toml");
    let settings = std::fs::read_to_string(&config).unwrap();
    std::fs::write(
        config,
        settings.replace("http://127.0.0.1:9", &server.uri()),
    )
    .unwrap();
    let calls: Vec<_> = [0, 2, 2, 6]
        .into_iter()
        .enumerate()
        .map(|(index, done)| {
            let args = json!({"steps": six_steps(done, "title")});
            json!({"index":index,"id":format!("plan-{index}"),"type":"function",
            "function":{"name":"set_plan","arguments":args.to_string()}})
        })
        .collect();
    for (delta, reason) in [
        (json!({"role":"assistant","tool_calls":calls}), "tool_calls"),
        (json!({"role":"assistant","content":"Finished"}), "stop"),
    ] {
        let chunk = json!({"choices":[{"index":0,"delta":delta,"finish_reason":null}]});
        let end = json!({"choices":[{"index":0,"delta":{},"finish_reason":reason}]});
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(
                format!("data: {chunk}\n\ndata: {end}\n\ndata: [DONE]\n\n"),
                "text/event-stream",
            ))
            .up_to_n_times(1)
            .mount(&server)
            .await;
    }
    let mut client = fixture.client().await;
    let opened = snapshot(client.ok("session/open", json!({"cwd":fixture.cwd})).await);
    let plans = run_plan_turn(&mut client, &opened).await;
    assert_progress(&plans, "set_plan");
    check_snapshots(client, &opened, &plans, &plans[2..]).await;
}

fn claude_call(id: &str, name: &str, input: Value, failed: bool) -> [Value; 2] {
    [
        emit(
            json!({"type":"assistant","message":{"id":format!("msg-{id}"),"role":"assistant",
            "content":[{"type":"tool_use","name":name,"id":id,"input":input}]}}),
        ),
        emit(json!({"type":"user","message":{"role":"user","content":[
            {"type":"tool_result","tool_use_id":id,"is_error":failed,"content":"result"}
        ]}})),
    ]
}

fn claude_fixture(frames: Vec<Value>) -> RuntimeFixture {
    let fixture = RuntimeFixture::new(CLAUDE);
    let initialize = vec![
        expect(json!({"type":"control_request","request":{"subtype":"initialize"}})),
        emit(
            json!({"type":"control_response","response":{"subtype":"success","request_id":"$id",
            "response":{"commands":[]}}}),
        ),
    ];
    fixture.script_for_launch(1, initialize.clone());
    let mut script = initialize;
    script.push(expect(json!({"type":"user"})));
    script.extend(frames);
    script.push(emit(
        json!({"type":"result","subtype":"success","is_error":false,
        "terminal_reason":"completed","result":"done"}),
    ));
    fixture.script_for_launch(0, script);
    fixture
}

#[tokio::test]
async fn claude_only_publishes_successful_todo_writes() {
    let mut frames = Vec::new();
    for (id, done) in [("first", 0), ("second", 2), ("repeat", 2), ("last", 6)] {
        let mut todos = six_steps(done, "content");
        todos[2]["activeForm"] = json!("Checking results");
        frames.extend(claude_call(id, "TodoWrite", json!({"todos":todos}), false));
    }
    frames.extend(claude_call(
        "failed",
        "TodoWrite",
        json!({"todos":[]}),
        true,
    ));
    frames.extend(claude_call(
        "approval",
        "ExitPlanMode",
        json!({"plan":"- [ ] Approval"}),
        false,
    ));
    frames.extend(claude_call("jobs", "TaskList", json!({"todos":[]}), false));
    frames.push(emit(
        json!({"type":"assistant","message":{"id":"text","role":"assistant",
        "content":[{"type":"text","text":"- [ ] ordinary Markdown"}]}}),
    ));
    let fixture = claude_fixture(frames);
    let mut client = fixture.client();
    let opened = open(&mut client, &fixture, None).await;
    let plans = run_plan_turn(&mut client, &opened).await;
    assert_progress(&plans, "claude");
    assert_eq!(plans[1]["steps"][2]["active_form"], "Checking results");
    check_snapshots(client, &opened, &plans, &plans[2..]).await;
    assert_script_followed(&fixture);
}

#[tokio::test]
async fn claude_children_keep_their_own_plan_even_when_the_call_id_matches_the_parent() {
    let root = json!({"todos":[{"content":"Parent","status":"in_progress"}]});
    let child = json!({"todos":[{"content":"Child","status":"pending"}]});
    let mut frames = claude_call("same", "TodoWrite", root.clone(), false).to_vec();
    for (id, args, fails) in [("same", child, false), ("error", json!({"todos":[]}), true)] {
        for mut frame in claude_call(id, "TodoWrite", args, fails) {
            frame["emit"]["parent_tool_use_id"] = json!("spawn");
            frame["emit"]["agent_id"] = json!("worker-1");
            frames.push(frame);
        }
    }
    frames.push(emit(json!({"type":"system","subtype":"task_notification",
        "task_id":"worker-1","tool_use_id":"spawn","status":"completed","summary":"done"})));
    frames.extend(claude_call("repeat", "TodoWrite", root, false));
    let fixture = claude_fixture(frames);
    let mut client = fixture.client();
    let opened = open(&mut client, &fixture, None).await;
    let plans = run_plan_turn(&mut client, &opened).await;
    assert_eq!(plans.len(), 2, "{plans:?}");
    assert!(plans[0].get("agent_id").is_none());
    assert_eq!(plans[0]["steps"][0]["title"], "Parent");
    assert_eq!(plans[1]["agent_id"], "worker-1");
    assert_eq!(plans[1]["steps"][0]["title"], "Child");
    check_snapshots(client, &opened, &plans, &plans).await;
    assert_script_followed(&fixture);
}

fn codex_fixture(frames: Vec<Value>) -> RuntimeFixture {
    let fixture = RuntimeFixture::new(CODEX);
    let reply = |result: Value| emit(json!({"id":"$id","result":result}));
    let initialize = |method: &str| {
        vec![
            expect(json!({"method":"initialize"})),
            reply(json!({"userAgent":"fake/0.171.0 (test)"})),
            expect(json!({"method":"initialized"})),
            expect(json!({"method":method})),
            reply(json!({"thread":{"id":"root","turns":[]},"model":"gpt-fake"})),
            expect(json!({"method":"model/list"})),
            reply(json!({"data":[],"nextCursor":null})),
            expect(json!({"method":"skills/list"})),
            reply(json!({"data":[]})),
            expect(json!({"method":"thread/goal/get"})),
            reply(json!({"goal":null})),
        ]
    };
    let turn = json!({"id":"active","items":[],"status":"inProgress"});
    let mut script = initialize("thread/start");
    script.push(expect(json!({"method":"turn/start"})));
    script.push(reply(json!({"turn":turn})));
    script.push(emit(
        json!({"method":"turn/started","params":{"threadId":"root","turn":turn}}),
    ));
    script.extend(frames);
    script.push(emit(json!({"method":"turn/completed","params":{
        "threadId":"root","turn":{"id":"active","items":[],"status":"completed"}}})));
    fixture.script_for_launch(0, script);
    fixture.script_for_launch(1, initialize("thread/resume"));
    fixture
}

fn codex_plan(thread: &str, turn: &str, done: usize) -> Value {
    let mut plan = six_steps(done, "step");
    if let Some(current) = plan.get_mut(done) {
        current["status"] = json!("inProgress");
    }
    emit(json!({"method":"turn/plan/updated","params":{
        "threadId":thread,"turnId":turn,"explanation":"Build and check","plan":plan
    }}))
}

#[tokio::test]
async fn codex_plan_notifications_belong_to_the_active_turn() {
    let fixture = codex_fixture(vec![
        codex_plan("root", "active", 0),
        codex_plan("root", "active", 2),
        codex_plan("other", "active", 1),
        codex_plan("root", "active", 2),
        codex_plan("root", "active", 6),
        codex_plan("root", "obsolete", 4),
    ]);
    let mut client = fixture.client();
    let opened = open(&mut client, &fixture, None).await;
    let plans = run_plan_turn(&mut client, &opened).await;
    assert_progress(&plans, "codex");
    assert_eq!(plans[1]["explanation"], "Build and check");
    check_snapshots(client, &opened, &plans, &plans[2..]).await;
    assert_script_followed(&fixture);
}

#[tokio::test]
async fn codex_plan_updates_on_a_registered_child_thread_are_scoped_to_that_child() {
    let fixture = codex_fixture(vec![
        codex_plan("root", "active", 2),
        emit(
            json!({"method":"item/completed","params":{"threadId":"root","turnId":"active",
            "item":{"type":"subAgentActivity","id":"spawn","kind":"started",
                "agentThreadId":"child","agentPath":"root/child"}}}),
        ),
        emit(json!({"method":"turn/started","params":{
            "threadId":"child","turn":{"id":"child-turn","items":[],"status":"inProgress"}}})),
        codex_plan("child", "child-turn", 6),
        codex_plan("child", "old-child-turn", 1),
        emit(json!({"method":"turn/completed","params":{
            "threadId":"child","turn":{"id":"child-turn","items":[],"status":"completed"}}})),
        codex_plan("child", "child-turn", 0),
    ]);
    let mut client = fixture.client();
    let opened = open(&mut client, &fixture, None).await;
    let plans = run_plan_turn(&mut client, &opened).await;
    assert_eq!(plans.len(), 2, "{plans:?}");
    assert!(plans[0].get("agent_id").is_none());
    assert_eq!(plans[0]["steps"][2]["status"], "in_progress");
    assert_eq!(plans[1]["agent_id"], "child");
    assert_eq!(plans[1]["steps"][5]["status"], "completed");
    check_snapshots(client, &opened, &plans, &plans).await;
    assert_script_followed(&fixture);
}

async fn agy_session(updates: Vec<Value>) -> (Fixture, Client, Snapshot) {
    let fixture = Fixture::new();
    let bin = fixture.root.path().join("bin");
    std::fs::create_dir(&bin).unwrap();
    fake_agy::install_fake_agy(&bin, &fixture.root.path().join("fake-agy.mjs"));
    let steps: Vec<_> = updates
        .into_iter()
        .map(|update| json!({"notify":{"params":{"update":update}}}))
        .collect();
    fixture.script(json!({"turns":[{"steps":steps}]}));
    let scenario = fixture.root.path().join("script.json");
    let mut client = fixture
        .client_with_env(
            crate::support::minimal_search_path(&[&bin]),
            &[("FAKE_AGY_SCENARIO", scenario.to_str().unwrap())],
        )
        .await;
    let opened = snapshot(
        client
            .ok("session/open", json!({"cwd":fixture.cwd,"runtime":"agy"}))
            .await,
    );
    (fixture, client, opened)
}

#[tokio::test]
async fn agy_structured_plans_replace_tool_cards_and_survive_resume() {
    let (_fixture, mut client, opened) = agy_session(vec![
        json!({"sessionUpdate":"plan","entries":six_steps(0, "content")}),
        json!({"sessionUpdate":"plan_update","plan":{"type":"items","entries":six_steps(2, "content")}}),
        json!({"sessionUpdate":"plan","entries":six_steps(2, "content")}),
        json!({"sessionUpdate":"plan","entries":six_steps(6, "content")}),
        json!({"sessionUpdate":"plan_update","plan":{"type":"markdown","content":"- [ ] Not steps"}}),
        json!({"sessionUpdate":"plan_update","plan":{"type":"file","uri":"file:///plan.md"}}),
        json!({"sessionUpdate":"plan","_meta":{"isReplay":true},"entries":[]}),
    ]).await;
    let plans = run_plan_turn(&mut client, &opened).await;
    assert_progress(&plans, "agy");
    check_snapshots(client, &opened, &plans, &plans[2..]).await;
}

#[tokio::test]
async fn agy_named_plans_retract_only_the_requested_id_and_do_not_resurface_on_reopen() {
    let update = |id: &str, entries: Vec<Value>| {
        json!({
            "sessionUpdate":"plan_update","plan":{"planId":id,"type":"items","entries":entries}
        })
    };
    let (_fixture, mut client, opened) = agy_session(vec![
        json!({"sessionUpdate":"plan","entries":six_steps(2, "content")}),
        update("a", six_steps(0, "content")),
        update("b", six_steps(0, "content")),
        update("a", six_steps(0, "content")),
        json!({"sessionUpdate":"plan_removed","planId":"b"}),
        json!({"sessionUpdate":"plan_removed","planId":"b"}),
        json!({"sessionUpdate":"plan_removed","planId":"missing"}),
        json!({"sessionUpdate":"plan","entries":[]}),
        update("b", six_steps(2, "content")),
        update("b", vec![]),
    ])
    .await;
    let plans = run_plan_turn(&mut client, &opened).await;
    let changes: Vec<_> = plans
        .iter()
        .map(|plan| {
            (
                plan["plan_id"].as_str(),
                plan["steps"].as_array().unwrap().len(),
            )
        })
        .collect();
    assert_eq!(
        changes,
        [
            (None, 6),
            (Some("a"), 6),
            (Some("b"), 6),
            (Some("b"), 0),
            (None, 0),
            (Some("b"), 6),
            (Some("b"), 0),
        ]
    );
    check_snapshots(client, &opened, &plans, &plans[1..2]).await;
}

#[tokio::test]
async fn agy_update_steps_folds_successful_tool_results_and_direct_updates_into_the_same_plan() {
    let mut two = six_steps(2, "title");
    two[0]["status"] = json!("done");
    two[1]["status"] = json!("done");
    let completed =
        json!({"sessionUpdate":"tool_call_update","toolCallId":"work","status":"completed"});
    let (_fixture, mut client, opened) = agy_session(vec![
        json!({"sessionUpdate":"update_steps","planId":"release","steps":six_steps(0, "title")}),
        json!({"sessionUpdate":"tool_call","name":"update_steps","toolCallId":"work","status":"in_progress",
            "rawInput":{"planId":"release","steps":json!(two).to_string(),"explanation":"Next checks"}}),
        completed.clone(),
        completed,
        json!({"sessionUpdate":"plan_update","plan":{"type":"items","planId":"release","entries":six_steps(6, "content")}}),
        json!({"sessionUpdate":"tool_call","name":"update_steps","toolCallId":"failed","status":"failed",
            "rawInput":{"planId":"release","steps":[]}}),
        json!({"sessionUpdate":"tool_call","name":"update_steps","toolCallId":"unfinished","status":"in_progress",
            "rawInput":{"planId":"release","steps":[]}}),
    ]).await;
    let plans = run_plan_turn(&mut client, &opened).await;
    assert_progress(&plans, "agy");
    assert!(plans.iter().all(|p| p["plan_id"] == "release"));
    assert_eq!(plans[1]["explanation"], "Next checks");
    check_snapshots(client, &opened, &plans, &plans[2..]).await;
}

#[tokio::test]
async fn agy_keeps_mixed_step_states_when_a_child_updates_and_removes_the_same_plan_id() {
    let (_fixture, mut client, opened) = agy_session(vec![
        json!({"sessionUpdate":"update_steps","planId":"build","steps":[
            {"id":"init","title":"Init","status":"done"},
            {"id":"linux","title":"Build","status":"in_progress"},
            {"id":"mac","title":"Build","status":"pending"},
            {"id":"optional","title":"Report","status":"skipped"},
            {"id":"deploy","title":"Publish","status":"failed"}
        ]}),
        json!({"sessionUpdate":"tool_call","toolCallId":"child-steps","name":"update_steps",
            "_meta":{"agentId":"child"},"status":"in_progress",
            "rawInput":{"planId":"build","steps":[{"title":"Check output","status":"pending"}]}}),
        json!({"sessionUpdate":"tool_call_update","toolCallId":"child-steps","status":"completed",
            "_meta":{"is_mcp_tool_call":false}}),
        json!({"sessionUpdate":"plan_removed","planId":"build","_meta":{"agentId":"child"}}),
        json!({"sessionUpdate":"plan_update","plan":{"type":"items","planId":"build","entries":[{}]}}),
    ]).await;
    let plans = run_plan_turn(&mut client, &opened).await;
    assert_eq!(plans.len(), 3);
    assert!(plans[0].get("agent_id").is_none());
    assert_eq!(
        plans[0]["steps"],
        json!([
            {"id":"init","title":"Init","status":"completed"},
            {"id":"linux","title":"Build","status":"in_progress"},
            {"id":"mac","title":"Build","status":"pending"},
            {"id":"optional","title":"Report","status":"skipped"},
            {"id":"deploy","title":"Publish","status":"failed"}
        ])
    );
    assert_eq!(plans[1]["agent_id"], "child");
    assert_eq!(plans[2]["agent_id"], "child");
    assert_eq!(plans[2]["steps"], json!([]));
    check_snapshots(client, &opened, &plans, &plans[..1]).await;
}
