use std::time::Duration;

use super::runtime_e2e::{follow_ups, submit, submit_op, until_turn_started};
use super::{Client, Fixture, is_completed, open_fake, snapshot, user_input};
use serde_json::{Value, json};
use tiechui_protocol::app::{ResumeMode, Snapshot};
use tiechui_protocol::{
    EventKind, Item, KnownItem, QueuePauseReason, QueuedInput, QueuedInputState, TurnStatus,
};
use tokio::process::Child;

const PASTED: &str = "<pasted-text label=\"one\">\nfirst\n</pasted-text>";
const PNG: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR4nGP4z8DwHwAFAAH/iZk9HQAAAABJRU5ErkJggg==";

impl Fixture {
    async fn daemon(&self) -> Child {
        let socket = self.home.join("queue.sock");
        let child = self
            .app_server()
            .arg("--socket")
            .arg(&socket)
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            while tokio::net::UnixStream::connect(&socket).await.is_err() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("daemon did not open its socket");
        child
    }

    fn connect(&self) -> Client {
        let mut command = self.app_server();
        command.arg("--connect").arg(self.home.join("queue.sock"));
        Client::spawn(command)
    }

    fn deliveries(&self) -> Vec<String> {
        self.log_lines()
            .into_iter()
            .filter(|s| s.starts_with("steer ") || s.starts_with("start_turn "))
            .collect()
    }
}

fn approval_turn() -> Value {
    json!({"steps":[{"op":"approval","values":["echo SHOULD_NOT_ARRIVE"]}]})
}

fn pause(paused: bool) -> Value {
    json!({"kind":"set_queue_paused","paused":paused})
}

fn is_approval(event: &EventKind) -> bool {
    matches!(event, EventKind::ApprovalRequested { .. })
}

async fn start_at_approval(client: &mut Client, thread: &str) {
    submit_op(client, thread, user_input("start")).await;
    client.until(is_approval).await;
}

async fn paused_inputs(client: &mut Client, thread: &str, texts: &[&str]) -> Vec<QueuedInput> {
    submit_op(client, thread, pause(true)).await;
    for text in texts {
        submit_op(client, thread, user_input(text)).await;
    }
    follow_ups(client, texts.len()).await
}

fn queue(view: &Snapshot) -> (&[QueuedInput], &[QueuedInput], bool) {
    view.events
        .iter()
        .find_map(|e| match &e.event {
            EventKind::QueueUpdated {
                steering,
                follow_up,
                paused,
                ..
            } => Some((steering.as_slice(), follow_up.as_slice(), *paused)),
            _ => None,
        })
        .expect("missing queue in snapshot")
}

fn users(view: &Snapshot) -> Vec<Value> {
    view.events
        .iter()
        .flat_map(|e| match &e.event {
            EventKind::ThreadStarted { thread, .. } => thread.turns.as_slice(),
            _ => &[],
        })
        .flat_map(|turn| &turn.items)
        .filter_map(|item| match item {
            Item::Known(KnownItem::UserMessage {
                message_id,
                client_id,
                content,
                ..
            }) => Some(json!([message_id, client_id, content])),
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn external_daemon_restores_order_pause_move_receipts_and_delivers_once() {
    let fixture = Fixture::new();
    fixture.script(json!({"turns":[approval_turn()]}));
    let delivered = check_restart(&fixture, json!({
        "cwd":fixture.cwd,"runtime":"fake","runtime_options":{"effort":"high","service_tier":"fast"}
    })).await;
    let expected = ["start", "C", "A", &format!("{PASTED}\n\nB")]
        .map(|text| format!("start_turn {}", json!(text)));
    assert_eq!(fixture.deliveries(), expected);
    assert_eq!(
        delivered[0].target.runtime_options.effort.as_deref(),
        Some("high")
    );
}

async fn native_provider(fixture: &Fixture, gates: u64) -> wiremock::MockServer {
    use wiremock::matchers::method;
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let provider = MockServer::start().await;
    let questions = json!({"questions":[{"id":"gate","header":"Gate","question":"Continue?"}]});
    let gate = json!({"choices":[{"index":0,"delta":{"tool_calls":[{
        "index":0,"id":"approval","type":"function","function":{
            "name":"request_user_input","arguments":questions.to_string()
        }}]},"finish_reason":"tool_calls"}]});
    let done = json!({"choices":[{"index":0,"delta":{"content":"done"},"finish_reason":"stop"}]});
    for (response, count) in [(gate, gates), (done, 3)] {
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(
                format!("data: {response}\n\ndata: [DONE]\n\n"),
                "text/event-stream",
            ))
            .up_to_n_times(count)
            .mount(&provider)
            .await;
    }
    std::fs::write(
        fixture.home.join("providers.toml"),
        format!(
            r#"[fixture]
wire = "openai-completions"
base_url = "{}"
api_key_env = "TC_E2E_FAKE_KEY"
models = [{{ id = "model", context_window = 200000, max_output = 4096, images = true }}]
"#,
            provider.uri()
        ),
    )
    .unwrap();
    provider
}

#[tokio::test]
async fn native_daemon_restores_order_pause_move_receipts_and_delivers_once() {
    let fixture = Fixture::new();
    let provider = native_provider(&fixture, 1).await;
    let delivered = check_restart(&fixture, json!({"cwd":fixture.cwd})).await;
    assert_eq!(delivered[0].target.runtime, "chui");
    let requests = provider.received_requests().await.unwrap();
    assert_eq!(requests.len(), 4);
    for (request, input) in requests[1..].iter().zip(delivered) {
        let body: Value = serde_json::from_slice(&request.body).unwrap();
        let parts = &body["messages"].as_array().unwrap().last().unwrap()["content"];
        assert_eq!(parts[0]["text"], json!(input.content)[0]["text"]);
        if input.client_id.as_deref() == Some("client-B") {
            assert_eq!(parts[1]["type"], "image_url");
        }
    }
}

#[tokio::test]
async fn native_crash_releases_an_unsent_reservation_and_preserves_the_remaining_queue() {
    let fixture = Fixture::new();
    let provider = native_provider(&fixture, 2).await;
    let mut daemon = fixture.daemon().await;
    let mut writer = fixture.connect();
    let opened = snapshot(writer.ok("session/open", json!({"cwd":fixture.cwd})).await);
    let thread = &opened.thread_id.0;
    let view = json!({"thread_id":thread});
    let reopen = json!({"path":opened.path});
    start_at_approval(&mut writer, thread).await;
    submit_op(&mut writer, thread, pause(true)).await;
    for text in ["B", "D"] {
        submit(&mut writer, thread, text, "steer").await;
    }
    submit_op(&mut writer, thread, user_input("A")).await;
    let before = snapshot(writer.ok("session/snapshot", view.clone()).await);
    let ([b, d], [a], true) = queue(&before) else {
        panic!("wrong queues")
    };
    submit_op(
        &mut writer,
        thread,
        json!({"kind":"send_queued_now","message_id":b.message_id}),
    )
    .await;
    let reserved = snapshot(writer.ok("session/snapshot", view.clone()).await);
    assert_eq!(queue(&reserved).0[0].state, QueuedInputState::Sending);
    daemon.kill().await.unwrap();
    drop(writer);

    let mut daemon = fixture.daemon().await;
    let mut reader = fixture.connect();
    let restored = snapshot(reader.ok("session/open", reopen.clone()).await);
    assert_eq!(
        queue(&restored),
        queue(&before),
        "reservation outlived its turn"
    );
    assert_eq!(provider.received_requests().await.unwrap().len(), 1);
    submit_op(&mut reader, thread, pause(false)).await;
    reader.until(is_approval).await;
    submit_op(&mut reader, thread, pause(true)).await;
    let active = snapshot(reader.ok("session/snapshot", view).await);
    assert_eq!(queue(&active).1, [d.clone(), a.clone()]);
    daemon.kill().await.unwrap();
    drop(reader);

    let mut reader = fixture.client().await;
    let restored = snapshot(reader.ok("session/open", reopen).await);
    assert_eq!(
        queue(&restored),
        queue(&active),
        "remaining steer returned to the wrong queue"
    );
    assert_eq!(
        &users(&restored)[1..],
        [json!([b.message_id, null, b.content])]
    );
    assert_eq!(provider.received_requests().await.unwrap().len(), 2);
}

async fn check_restart(fixture: &Fixture, open: Value) -> Vec<QueuedInput> {
    let mut daemon = fixture.daemon().await;
    let mut writer = fixture.connect();
    let mut peer = fixture.connect();
    let opened = snapshot(writer.ok("session/open", open).await);
    let reopen = json!({"path":opened.path});
    peer.ok("session/open", reopen.clone()).await;
    let view = json!({"thread_id":opened.thread_id});
    let submit = |op: Value| json!({"thread_id":opened.thread_id, "op":op});
    start_at_approval(&mut writer, &opened.thread_id.0).await;
    for text in ["A", "B", "C"] {
        let mut input = user_input(text);
        input["client_id"] = json!(format!("client-{text}"));
        if text == "B" {
            input["content"] = json!([
                {"kind":"text","text":format!("{PASTED}\n\nB")},
                {"kind":"image","mime_type":"image/png","data":PNG}
            ]);
        }
        writer.ok("session/submit", submit(input)).await;
    }
    let follow_up = follow_ups(&mut peer, 3).await;
    let [a, b, c] = follow_up.as_slice() else {
        unreachable!()
    };
    assert_eq!(json!(b.content)[1]["kind"], "image");
    writer.ok("session/submit", submit(pause(true))).await;
    let movement = |id: &str, anchor: &QueuedInput, position: &str| {
        submit(json!({
            "kind":"move_queued","operation_id":id,"message_id":c.message_id,
            "anchor_id":anchor.message_id,"position":position
        }))
    };
    let drag = movement("drag", a, "before");
    writer.send("session/submit", drag.clone()).await;
    peer.until(|kind| {
        matches!(kind, EventKind::QueueUpdated { follow_up, paused:true, .. }
        if follow_up.first() == Some(c))
    })
    .await;
    let before = snapshot(peer.ok("session/snapshot", view.clone()).await);
    let order = [c.clone(), a.clone(), b.clone()];
    assert_eq!(queue(&before), ([].as_slice(), order.as_slice(), true));
    daemon.kill().await.unwrap();
    drop((writer, peer));

    fixture.script(json!({"turns":[{"steps":[]},{"steps":[]},{"steps":[]}]}));
    let mut daemon = fixture.daemon().await;
    let mut writer = fixture.connect();
    let mut peer = fixture.connect();
    tokio::join!(
        writer.ok("initialize", json!({"protocol_version":1})),
        peer.ok("initialize", json!({"protocol_version":1})),
    );
    let resume = json!({
        "path":opened.path,"resume_token":before.resume_token,"since_seq":before.seq,"defer_images":true
    });
    let (restored, second) = tokio::join!(
        writer.ok("session/open", resume),
        peer.ok("session/open", reopen.clone()),
    );
    let restored = snapshot(restored);
    let second = snapshot(second);
    assert_eq!(restored.thread_id, opened.thread_id);
    assert_eq!(second.thread_id, restored.thread_id);
    assert_eq!(restored.mode, Some(ResumeMode::Full));
    assert_eq!(second.mode, Some(ResumeMode::Full));
    assert_ne!(restored.resume_token, before.resume_token);
    assert_eq!(second.resume_token, restored.resume_token);
    assert_eq!(
        queue(&restored),
        queue(&before),
        "restart lost pending messages or pause"
    );
    assert_eq!(queue(&second), queue(&before));
    let replay_input = |input: &QueuedInput| {
        submit(json!({"kind":"user_input","delivery":"follow_up",
            "client_id":input.client_id,"content":input.content}))
    };
    peer.ok("session/submit", replay_input(b)).await;
    let pending = snapshot(peer.ok("session/snapshot", view.clone()).await);
    assert_eq!(
        queue(&pending),
        queue(&before),
        "replayed input duplicated a queued message"
    );
    peer.ok("session/submit", movement("key", b, "after")).await;
    writer.ok("session/submit", drag.clone()).await;
    let replayed = snapshot(writer.ok("session/snapshot", view.clone()).await);
    assert_eq!(
        queue(&replayed).1,
        follow_up,
        "lost move receipt overrode newer order"
    );
    let conflict = peer
        .call("session/submit", movement("drag", b, "after"))
        .await
        .unwrap_err();
    assert_eq!(conflict["data"]["kind"], "operation_conflict");
    writer
        .ok("session/submit", movement("restore", a, "before"))
        .await;
    writer.ok("session/submit", submit(pause(false))).await;
    for _ in &order {
        tokio::join!(writer.until(is_completed), peer.until(is_completed));
    }
    writer.ok("session/close", view.clone()).await;
    let remaining = snapshot(peer.ok("session/snapshot", view.clone()).await);
    assert_eq!(remaining.thread_id, opened.thread_id);
    assert_eq!(queue(&remaining), ([].as_slice(), [].as_slice(), false));
    let cursor = json!({
        "path":opened.path,"resume_token":remaining.resume_token,"since_seq":remaining.seq
    });
    let (full, delta) = tokio::join!(
        writer.ok("session/open", reopen.clone()),
        peer.ok("session/open", cursor),
    );
    assert_eq!(snapshot(full).mode, Some(ResumeMode::Full));
    assert_eq!(snapshot(delta).mode, Some(ResumeMode::Delta));
    daemon.kill().await.unwrap();
    drop((writer, peer));

    let mut daemon = fixture.daemon().await;
    let mut reader = fixture.connect();
    let done = snapshot(reader.ok("session/open", reopen).await);
    assert_eq!(queue(&done), ([].as_slice(), [].as_slice(), false));
    reader.ok("session/submit", drag).await;
    reader.ok("session/submit", submit(pause(true))).await;
    for input in &order {
        reader.ok("session/submit", replay_input(input)).await;
        let duplicate = submit(json!({"kind":"send_queued_now","message_id":input.message_id}));
        let error = reader.call("session/submit", duplicate).await.unwrap_err();
        assert_eq!(error["data"]["kind"], "message_not_found");
    }
    let after = snapshot(reader.ok("session/snapshot", view).await);
    assert_eq!(
        queue(&after),
        ([].as_slice(), [].as_slice(), true),
        "delivered message came back"
    );
    assert_eq!(
        &users(&after)[1..],
        order
            .each_ref()
            .map(|input| { json!([input.message_id, input.client_id, input.content]) })
    );
    daemon.kill().await.unwrap();
    order.into()
}

#[tokio::test]
async fn another_server_can_open_the_session_only_after_the_writer_exits() {
    let fixture = Fixture::new();
    fixture.script(json!({"turns":[]}));
    let mut owner = fixture.client().await;
    let opened = open_fake(&mut owner, &fixture).await;
    let mut other = fixture.client().await;
    let reopen = json!({"path":opened.path});
    let error = other
        .call("session/open", reopen.clone())
        .await
        .unwrap_err();
    assert_eq!(error["code"], -32000);
    assert!(
        error["message"]
            .as_str()
            .unwrap()
            .contains("cannot acquire writer lock")
    );

    assert!(owner.finish().await.success());
    let restored = snapshot(other.ok("session/open", reopen).await);
    assert_eq!(restored.thread_id, opened.thread_id);
    assert!(other.finish().await.success());
}

#[tokio::test]
async fn a_dispatched_steer_without_a_receipt_stays_in_flight_after_a_crash() {
    let fixture = Fixture::new();
    fixture.script(json!({"steer_delay_ms":60000,"turns":[approval_turn()]}));
    let mut daemon = fixture.daemon().await;
    let mut client = fixture.connect();
    let opened = open_fake(&mut client, &fixture).await;
    let thread = &opened.thread_id.0;
    let view = json!({"thread_id":thread});
    start_at_approval(&mut client, thread).await;
    let inputs = paused_inputs(&mut client, thread, &["A", "B"]).await;
    let send = json!({"kind":"send_queued_now","message_id":inputs[1].message_id});
    submit_op(&mut client, thread, send.clone()).await;
    let before = snapshot(client.ok("session/snapshot", view.clone()).await);
    assert_eq!(queue(&before).0[0].state, QueuedInputState::Sending);
    assert_eq!(fixture.log_lines().last().unwrap(), "steer B");
    daemon.kill().await.unwrap();
    drop(client);

    fixture.script(json!({"turns":[{"steps":[]}]}));
    let mut daemon = fixture.daemon().await;
    let mut client = fixture.connect();
    let restored = snapshot(client.ok("session/open", json!({"path":opened.path})).await);
    assert_eq!(
        queue(&restored),
        queue(&before),
        "unconfirmed steer became retryable"
    );
    let error = client
        .call("session/submit", json!({"thread_id":thread,"op":send}))
        .await
        .unwrap_err();
    assert_eq!(error["data"]["kind"], "in_flight");
    submit_op(&mut client, thread, pause(false)).await;
    client.until(is_completed).await;
    let done = snapshot(client.ok("session/snapshot", view).await);
    assert_eq!(queue(&done), (queue(&before).0, [].as_slice(), false));
    assert_eq!(users(&done).len(), 2);
    assert_eq!(users(&done)[1][0], json!(inputs[0].message_id));
    assert_eq!(
        fixture.deliveries(),
        ["start_turn \"start\"", "steer B", "start_turn \"A\""]
    );
    daemon.kill().await.unwrap();
}

#[tokio::test]
async fn an_unconfirmed_batch_start_cannot_be_resent_after_a_crash() {
    let fixture = Fixture::new();
    fixture.script(json!({"turns":[{"pending_start":42}]}));
    let mut daemon = fixture.daemon().await;
    let mut client = fixture.connect();
    let opened = open_fake(&mut client, &fixture).await;
    let thread = &opened.thread_id.0;
    let mut batch = paused_inputs(&mut client, thread, &["A", "B"]).await;
    let send = json!({"kind":"send_all_queued","message_id":batch[0].message_id});
    submit_op(&mut client, thread, send.clone()).await;
    until_turn_started(&mut client).await;
    submit_op(&mut client, thread, pause(true)).await;
    assert_eq!(
        fixture.log_lines().last().unwrap(),
        "start_turn \"A\\n\\nB\""
    );
    daemon.kill().await.unwrap();
    drop(client);

    let mut daemon = fixture.daemon().await;
    let mut reader = fixture.connect();
    let restored = snapshot(reader.ok("session/open", json!({"path":opened.path})).await);
    for input in &mut batch {
        input.state = QueuedInputState::Sending;
    }
    assert_eq!(
        queue(&restored).1,
        batch,
        "lost dispatch evidence for the batch"
    );
    assert!(users(&restored).is_empty());
    submit_op(&mut reader, thread, pause(false)).await;
    let error = reader
        .call("session/submit", json!({"thread_id":thread,"op":send}))
        .await
        .unwrap_err();
    assert_eq!(error["data"]["kind"], "in_flight");
    assert_eq!(fixture.deliveries(), ["start_turn \"A\\n\\nB\""]);
    daemon.kill().await.unwrap();
}

#[tokio::test]
async fn only_a_rejected_batch_can_retry_and_its_accepted_followers_stay_delivered() {
    let fixture = Fixture::new();
    fixture.script(json!({"steer":"reject","turns":[approval_turn()]}));
    let mut client = fixture.client().await;
    let opened = open_fake(&mut client, &fixture).await;
    let thread = &opened.thread_id.0;
    let reopen = json!({"path":opened.path});
    let view = json!({"thread_id":thread});
    start_at_approval(&mut client, thread).await;
    let inputs = paused_inputs(&mut client, thread, &["A", "B", "C", "D"]).await;
    let [a, b, c, d] = inputs.as_slice() else {
        unreachable!()
    };
    for op in [
        json!({"kind":"edit_queued","message_id":b.message_id,"text":"edited"}),
        json!({"kind":"delete_queued","message_id":c.message_id}),
        json!({"kind":"retract","message_ids":[d.message_id]}),
    ] {
        submit_op(&mut client, thread, op).await;
    }
    let send =
        json!({"thread_id":thread,"op":{"kind":"send_all_queued","message_id":a.message_id}});
    let rejected = client
        .call("session/submit", send.clone())
        .await
        .unwrap_err();
    assert_eq!(rejected["data"]["kind"], "cannot_steer");
    let before = snapshot(client.ok("session/snapshot", view.clone()).await);
    let failed = queue(&before).1;
    assert_eq!(failed.len(), 2);
    assert_eq!(json!(failed[1].content)[0]["text"], "edited");
    assert!(
        failed
            .iter()
            .all(|input| input.failure.as_deref() == Some("the script rejects steering"))
    );
    assert!(client.finish().await.success());

    let mut daemon = fixture.daemon().await;
    let mut reader = fixture.connect();
    let restored = snapshot(reader.ok("session/open", reopen.clone()).await);
    assert_eq!(
        queue(&restored),
        queue(&before),
        "explicit refusal was lost on close"
    );
    submit_op(&mut reader, thread, pause(false)).await;
    let idle = snapshot(reader.ok("session/snapshot", view).await);
    assert_eq!(queue(&idle).1, failed);
    reader.ok("session/submit", send).await;
    reader.until(is_approval).await;
    daemon.kill().await.unwrap();
    drop(reader);

    let mut reader = fixture.client().await;
    let accepted = snapshot(reader.ok("session/open", reopen).await);
    assert_eq!(queue(&accepted), ([].as_slice(), [].as_slice(), false));
    assert_eq!(
        &users(&accepted)[1..],
        [
            json!([a.message_id, null, a.content]),
            json!([b.message_id, null, failed[1].content])
        ]
    );
    assert_eq!(
        fixture.deliveries(),
        [
            "start_turn \"start\"",
            "steer Aedited",
            "start_turn \"A\\n\\nedited\""
        ]
    );
}

#[tokio::test]
async fn concurrent_submissions_after_restart_do_not_reuse_the_original_receipt() {
    let fixture = Fixture::new();
    fixture.script(json!({"turns":[]}));
    let mut client = fixture.client().await;
    let opened = open_fake(&mut client, &fixture).await;
    let thread = &opened.thread_id.0;
    let first = paused_inputs(&mut client, thread, &["A"]).await;
    assert!(client.finish().await.success());

    let mut daemon = fixture.daemon().await;
    let mut writer = fixture.connect();
    let mut peer = fixture.connect();
    let reopen = json!({"path":opened.path});
    writer.ok("session/open", reopen.clone()).await;
    peer.ok("session/open", reopen).await;
    let op = |text: &str| json!({"thread_id":thread,"op":user_input(text)});
    let (b, c) = tokio::join!(
        writer.ok("session/submit", op("B")),
        peer.ok("session/submit", op("C")),
    );
    let rows = follow_ups(&mut writer, 3).await;
    assert_eq!(rows, follow_ups(&mut peer, 3).await);
    assert_eq!(rows[0], first[0]);
    for (body, result) in [("B", b), ("C", c)] {
        let row = rows
            .iter()
            .find(|input| json!(input.content)[0]["text"] == body)
            .unwrap();
        assert_eq!(json!(row.submission_id), result["submission_id"]);
        assert_ne!(
            row.submission_id, rows[0].submission_id,
            "new receipt aliases restored input"
        );
    }
    assert_ne!(rows[1].submission_id, rows[2].submission_id);
    daemon.kill().await.unwrap();
}

#[tokio::test]
async fn a_native_prompt_after_reopen_has_its_own_submission_id() {
    let fixture = Fixture::new();
    let prompts = fixture.home.join("prompts");
    std::fs::create_dir(&prompts).unwrap();
    std::fs::write(prompts.join("append.md"), "Add $ARGUMENTS").unwrap();
    let mut client = fixture.client().await;
    let opened = snapshot(client.ok("session/open", json!({"cwd": fixture.cwd})).await);
    let thread = &opened.thread_id.0;
    let prompt = |text: &str| json!({"kind":"run_command","name":"append","arguments":text});
    submit_op(&mut client, thread, pause(true)).await;
    submit_op(&mut client, thread, prompt("A")).await;
    let first = follow_ups(&mut client, 1).await;
    assert!(client.finish().await.success());

    let mut client = fixture.client().await;
    let restored = snapshot(
        client
            .ok("session/open", json!({"path": opened.path}))
            .await,
    );
    assert_eq!(queue(&restored).1, first);
    submit_op(&mut client, thread, prompt("B")).await;
    let rows = follow_ups(&mut client, 2).await;
    assert_eq!(rows[0], first[0]);
    assert_ne!(
        rows[0].submission_id, rows[1].submission_id,
        "command reused a queued receipt"
    );
}

fn first_queue_event(
    view: &Snapshot,
) -> (
    &[QueuedInput],
    &[QueuedInput],
    bool,
    Option<QueuePauseReason>,
) {
    view.events
        .iter()
        .find_map(|e| match &e.event {
            EventKind::QueueUpdated {
                steering,
                follow_up,
                paused,
                pause_reason,
            } => Some((
                steering.as_slice(),
                follow_up.as_slice(),
                *paused,
                *pause_reason,
            )),
            _ => None,
        })
        .expect("missing queue_updated in snapshot")
}

async fn check_queue_hold_restart(
    fixture: &Fixture,
    open: Value,
    decision: Value,
    after_restart_script: Option<Value>,
) {
    let mut daemon = fixture.daemon().await;
    let mut client = fixture.connect();
    let opened = snapshot(client.ok("session/open", open).await);
    let thread = &opened.thread_id.0;
    let reopen = json!({"path": opened.path});
    let view = json!({"thread_id": thread});

    submit_op(&mut client, thread, user_input("start")).await;
    let asked = client.until(is_approval).await;
    let EventKind::ApprovalRequested {
        approval_id,
        turn_id,
        ..
    } = &asked.last().unwrap().event.event
    else {
        unreachable!()
    };
    for text in ["A", "B"] {
        submit_op(&mut client, thread, user_input(text)).await;
    }
    let queued = follow_ups(&mut client, 2).await;

    submit_op(
        &mut client,
        thread,
        json!({
            "kind": "approval_response",
            "approval_id": approval_id,
            "turn_id": turn_id,
            "decision": decision,
        }),
    )
    .await;
    let done = client.until(is_completed).await;
    assert!(matches!(
        &done.last().unwrap().event.event,
        EventKind::TurnCompleted { turn } if turn.status == TurnStatus::Failed
    ));
    let before = snapshot(client.ok("session/snapshot", view.clone()).await);
    assert_eq!(
        first_queue_event(&before),
        (
            [].as_slice(),
            queued.as_slice(),
            true,
            Some(QueuePauseReason::TurnFailed)
        )
    );
    daemon.kill().await.unwrap();
    drop(client);

    if let Some(script) = after_restart_script {
        fixture.script(script);
    }
    let mut daemon = fixture.daemon().await;
    let mut client = fixture.connect();
    let restored = snapshot(client.ok("session/open", reopen).await);
    assert_eq!(
        first_queue_event(&restored),
        (
            [].as_slice(),
            queued.as_slice(),
            true,
            Some(QueuePauseReason::TurnFailed)
        )
    );

    submit_op(&mut client, thread, pause(false)).await;
    for _ in 0..2 {
        let done = client.until(is_completed).await;
        assert!(matches!(
            &done.last().unwrap().event.event,
            EventKind::TurnCompleted { turn } if turn.status == TurnStatus::Completed
        ));
    }
    let after = snapshot(client.ok("session/snapshot", view).await);
    assert_eq!(
        first_queue_event(&after),
        ([].as_slice(), [].as_slice(), false, None)
    );
    daemon.kill().await.unwrap();
}

#[tokio::test]
async fn queue_hold_external_daemon_restart_preserves_turn_failed_pause() {
    let fixture = Fixture::new();
    fixture.script(json!({"turns": [{
        "steps": [
            {"op": "approval", "values": ["echo gate"]},
            {"op": "turn_end", "status": "failed"}
        ]
    }]}));
    check_queue_hold_restart(
        &fixture,
        json!({"cwd": fixture.cwd, "runtime": "fake"}),
        json!({"kind": "allow_once"}),
        Some(json!({"turns": [{"steps": []}, {"steps": []}]})),
    )
    .await;
    assert_eq!(
        fixture.deliveries(),
        [
            "start_turn \"start\"",
            "start_turn \"A\"",
            "start_turn \"B\""
        ]
    );
}

#[tokio::test]
async fn queue_hold_native_daemon_restart_preserves_turn_failed_pause() {
    use wiremock::matchers::method;
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let fixture = Fixture::new();
    let provider = MockServer::start().await;
    let questions = json!({"questions":[{"id":"gate","header":"Gate","question":"Continue?"}]});
    let gate = json!({"choices":[{"index":0,"delta":{"tool_calls":[{
        "index":0,"id":"approval","type":"function","function":{
            "name":"request_user_input","arguments":questions.to_string()
        }}]},"finish_reason":"tool_calls"}]});
    let done = json!({"choices":[{"index":0,"delta":{"content":"done"},"finish_reason":"stop"}]});
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            format!("data: {gate}\n\ndata: [DONE]\n\n"),
            "text/event-stream",
        ))
        .up_to_n_times(1)
        .mount(&provider)
        .await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(400).set_body_json(
            json!({"error": {"type": "invalid_request_error", "message": "bad request"}}),
        ))
        .up_to_n_times(1)
        .mount(&provider)
        .await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            format!("data: {done}\n\ndata: [DONE]\n\n"),
            "text/event-stream",
        ))
        .up_to_n_times(2)
        .mount(&provider)
        .await;
    std::fs::write(
        fixture.home.join("providers.toml"),
        format!(
            r#"[fixture]
wire = "openai-completions"
base_url = "{}"
api_key_env = "TC_E2E_FAKE_KEY"
models = [{{ id = "model", context_window = 200000, max_output = 4096, images = true }}]
"#,
            provider.uri()
        ),
    )
    .unwrap();

    check_queue_hold_restart(
        &fixture,
        json!({"cwd": fixture.cwd}),
        json!({"kind": "accept", "content": {"answers": {"gate": {"answers": ["yes"]}}}}),
        None,
    )
    .await;
    assert_eq!(provider.received_requests().await.unwrap().len(), 4);
}
