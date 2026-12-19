use super::*;

const NOW: u64 = 1_800_000_000_000;

#[tokio::test]
async fn idle_compaction_is_a_host_preference_off_by_default() {
    let fixture = Fixture::new();
    let mut client = fixture.client();
    let get = "config/get";
    let key = "claude.idle_compaction";
    let field = "claude_idle_compaction";
    assert_eq!(client.ok(get, json!({})).await[field], false);
    assert!(
        client
            .call("config/update", json!({"key":key,"value":"true"}))
            .await
            .is_err()
    );
    client
        .ok("config/update", json!({"key":key,"value":true}))
        .await;
    assert!(client.finish().await.success());
    let mut reopened = fixture.client();
    assert_eq!(reopened.ok(get, json!({})).await[field], true);
    reopened
        .ok("config/update", json!({"key":key,"value":null}))
        .await;
    assert_eq!(reopened.ok(get, json!({})).await[field], false);
}

fn clock_client(fixture: &Fixture) -> Client {
    let clock = fixture.path("clock");
    std::fs::write(&clock, NOW.to_string()).unwrap();
    fixture.client_with(&[("CHUI_CLAUDE_CLOCK_FILE", clock.to_str().unwrap())])
}

fn start(id: &str, usage: Value) -> Value {
    frame(
        "stream_event",
        json!({
            "api_message_id": id, "ttft_ms": 1250,
            "event": {"type":"message_start", "message":{"id":id, "usage":usage}}
        }),
    )
}

fn cache(event: &EventKind) -> Option<&Value> {
    match event {
        EventKind::Extension { name, data } if name == "tiechui.prompt_cache" => Some(data),
        _ => None,
    }
}

fn clocks(events: &[SessionEvent]) -> Vec<&Value> {
    events
        .iter()
        .filter_map(|e| cache(&e.event.event))
        .collect()
}

#[tokio::test]
async fn a_compact_boundary_and_a_successful_clear_forget_the_previous_lifetime() {
    let fixture = Fixture::new();
    let mut script = handshake();
    let hour = json!({"cache_creation_input_tokens":120,
        "cache_creation":{"ephemeral_1h_input_tokens":120}});
    script.extend([
        user_message("go"),
        start("one", hour.clone()),
        system(
            "compact_boundary",
            json!({"compact_metadata":{"trigger":"auto","pre_tokens":120}}),
        ),
        start("read", usage_json(3, 0, 100, 0)),
        start("two", hour),
        result_ok("done"),
        user_message("/clear"),
        result_ok("cleared"),
        user_message("next"),
        start("after-clear", usage_json(2, 0, 110, 0)),
        result_ok("next"),
    ]);
    fixture.script(script);
    let mut client = clock_client(&fixture);
    let opened = open(&mut client, &fixture, None).await;
    let thread = &opened.thread_id.0;
    for (text, expected) in [
        ("go", vec!["measured", "reset", "none", "measured"]),
        ("/clear", vec!["reset"]),
        ("next", vec!["none"]),
    ] {
        submit(&mut client, thread, text, "follow_up").await;
        let events = client.until(is_completed).await;
        let sources: Vec<_> = clocks(&events)
            .into_iter()
            .map(|data| data["source"].as_str().unwrap())
            .collect();
        assert_eq!(sources, expected, "{text}");
    }
    assert_script_followed(&fixture);
}

#[tokio::test]
async fn replay_and_subagents_never_refresh_the_main_clock_even_on_reopen() {
    let fixture = Fixture::new();
    let hour = json!({"cache_creation_input_tokens":101,
        "cache_creation":{"ephemeral_1h_input_tokens":101}});
    let mut child = start("child", hour.clone());
    child["emit"]["parent_tool_use_id"] = json!("call");
    let mut agent = start("agent", hour.clone());
    agent["emit"]["agent_id"] = json!("agent");
    let mut replay = start("replayed", hour.clone());
    replay["emit"]["isReplay"] = json!(true);
    let mut first = handshake();
    first.extend([
        user_message("go"),
        start("main", hour.clone()),
        start("main", hour.clone()),
        child,
        agent,
        replay,
        result_ok("done"),
    ]);
    fixture.script_for_launch(0, first);
    let mut second = handshake();
    second.insert(1, start("main", hour.clone()));
    second.extend([
        user_message("again"),
        start("main", hour),
        start("fresh", usage_json(1, 0, 99, 0)),
        result_ok("done"),
    ]);
    fixture.script_for_launch(1, second);
    let mut client = clock_client(&fixture);
    let opened = open(&mut client, &fixture, None).await;
    submit(&mut client, &opened.thread_id.0, "go", "follow_up").await;
    let events = client.until(is_completed).await;
    let first = clocks(&events);
    assert_eq!(first.len(), 1, "{first:?}");
    client
        .ok("session/close", json!({"thread_id": opened.thread_id}))
        .await;
    let reopened = snapshot(
        client
            .ok("session/open", json!({"path": opened.path}))
            .await,
    );
    assert!(reopened.events.iter().all(|e| cache(&e.event).is_none()));
    submit(&mut client, &opened.thread_id.0, "again", "follow_up").await;
    let events = client.until(is_completed).await;
    assert_eq!(
        clocks(&events),
        [&json!({
            "source":"none", "last_request_at":1_799_999_998_750_u64, "context_tokens":100
        })]
    );
    assert_script_followed(&fixture);
}

#[tokio::test]
async fn only_pure_reads_inherit_a_known_lifetime() {
    let fixture = Fixture::new();
    let mut script = handshake();
    let mut read = start("read", usage_json(1, 0, 100, 0));
    read["emit"]["ttft_ms"] = json!(50);
    script.extend([
        user_message("go"),
        start("cold", usage_json(2, 0, 80, 0)),
        start(
            "write",
            json!({"cache_creation_input_tokens":90,
            "cache_creation":{"ephemeral_1h_input_tokens":90}}),
        ),
        read,
        start("unclassified", usage_json(2, 0, 100, 12)),
        start("unknown", usage_json(3, 0, 0, 0)),
        result_ok("done"),
    ]);
    fixture.script(script);
    let mut client = clock_client(&fixture);
    let opened = open(&mut client, &fixture, None).await;
    submit(&mut client, &opened.thread_id.0, "go", "follow_up").await;
    let events = client.until(is_completed).await;
    let clocks = clocks(&events);
    assert_eq!(
        clocks[2],
        &json!({"source":"measured","ttl_secs":3600,
        "last_request_at":1_799_999_999_950_u64,"context_tokens":101})
    );
    for (request, tokens) in [(0, 82), (3, 114), (4, 3)] {
        assert_eq!(
            clocks[request],
            &json!({"source":"none",
            "last_request_at":1_799_999_998_750_u64,"context_tokens":tokens})
        );
    }
}

#[tokio::test]
async fn mixed_writes_use_five_minutes_and_the_snapshot_keeps_the_last_request() {
    let fixture = Fixture::new();
    let mut script = handshake();
    script.extend([
        user_message("go"),
        start(
            "one",
            json!({"input_tokens": 10, "cache_creation_input_tokens": 90,
            "cache_creation":{"ephemeral_1h_input_tokens":90}}),
        ),
        start(
            "both",
            json!({"input_tokens": 2, "output_tokens": 3,
            "cache_read_input_tokens": 100, "cache_creation_input_tokens": 40,
            "cache_creation":{"ephemeral_5m_input_tokens":5, "ephemeral_1h_input_tokens":35}}),
        ),
        result_ok("done"),
    ]);
    fixture.script(script);
    let mut client = clock_client(&fixture);
    let opened = open(&mut client, &fixture, None).await;
    submit(&mut client, &opened.thread_id.0, "go", "follow_up").await;
    let events = client.until(is_completed).await;
    let clocks = clocks(&events);
    assert_eq!(
        clocks,
        [
            &json!({"source":"measured","ttl_secs":3600,"last_request_at":1_799_999_998_750_u64,"context_tokens":100}),
            &json!({"source":"measured","ttl_secs":300,"last_request_at":1_799_999_998_750_u64,"context_tokens":145}),
        ]
    );
    let snap = snapshot(
        client
            .ok("session/snapshot", json!({"thread_id":opened.thread_id}))
            .await,
    );
    assert_eq!(
        snap.events
            .iter()
            .filter_map(|e| cache(&e.event))
            .collect::<Vec<_>>(),
        [clocks[1]]
    );
    assert!(usages(&events).is_empty());
}
