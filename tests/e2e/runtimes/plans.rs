use serde_json::{Value, json};
use tiechui_protocol::app::Snapshot;
use tiechui_protocol::{Event, EventKind, Item, PLAN_EVENT, Turn, TurnStatus};
use wiremock::{Mock, MockServer, ResponseTemplate, matchers::method};

use super::{Client, Fixture, is_completed, snapshot, user_input};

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
