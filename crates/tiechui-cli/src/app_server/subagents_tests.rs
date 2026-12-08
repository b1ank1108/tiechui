#![allow(clippy::unwrap_used)]

use std::path::Path;

use serde_json::{Value, json};
use tiechui_model::{Content, Message, ModelId, Role, StopReason, ToolCall, ToolResult};
use tiechui_protocol::{Item, KnownItem, Turn};
use tiechui_session::{EntryKind, ModelRef, SessionStore};
use tokio_util::sync::CancellationToken;

use super::Server;
use super::tests::TestClient;

fn text(text: &str) -> Content {
    Content::Text {
        text: text.into(),
        opaque: None,
    }
}

fn message(role: Role, content: Vec<Content>) -> EntryKind {
    let assistant = role == Role::Assistant;
    EntryKind::Message {
        message: Message {
            role,
            content,
            opaque: None,
        },
        usage: None,
        model: assistant.then(|| ModelRef {
            provider: "mock".into(),
            model: ModelId("mock/m".into()),
        }),
        stop_reason: assistant.then_some(StopReason::EndTurn),
        reasoning: None,
        details: None,
    }
}

fn write_child(home: &Path, thread: &str, agent: &str, entries: Vec<EntryKind>) {
    let cwd = home.join("work");
    std::fs::create_dir_all(&cwd).unwrap();
    let path = home
        .join("state/subagents/sessions")
        .join(thread)
        .join(format!("{agent}.jsonl"));
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let cancel = CancellationToken::new();
    let mut store = SessionStore::open_or_create(&path, &cwd, &cancel).unwrap();
    for kind in entries {
        store.append(kind, &cancel).unwrap();
    }
}

fn child_run() -> Vec<EntryKind> {
    vec![
        message(Role::User, vec![text("list files")]),
        message(
            Role::Assistant,
            vec![
                Content::Thinking {
                    text: "use bash".into(),
                    redacted: false,
                    opaque: None,
                },
                Content::ToolCall(ToolCall {
                    id: "call-bash".into(),
                    name: "bash".into(),
                    arguments: json!({ "command": "ls" }),
                    opaque: None,
                }),
            ],
        ),
        message(
            Role::Tool,
            vec![Content::ToolResult(ToolResult {
                call_id: "call-bash".into(),
                content: vec![text("a.txt")],
                is_error: false,
            })],
        ),
        message(Role::Assistant, vec![text("found a.txt")]),
    ]
}

fn kinds(turns: &[Turn]) -> Vec<String> {
    turns
        .iter()
        .flat_map(|turn| &turn.items)
        .map(|item| match item {
            Item::Known(KnownItem::UserMessage { content, .. }) => {
                format!(
                    "user:{}",
                    serde_json::to_value(content).unwrap()[0]["text"]
                        .as_str()
                        .unwrap()
                )
            }
            Item::Known(KnownItem::Thinking { text, .. }) => format!("thinking:{text}"),
            Item::Known(KnownItem::ToolCall { name, .. }) => format!("call:{name}"),
            Item::Known(KnownItem::ToolResult { is_error, .. }) => format!("result:{is_error}"),
            Item::Known(KnownItem::AssistantMessage { text, .. }) => format!("assistant:{text}"),
            other => format!("{other:?}"),
        })
        .collect()
}

async fn read(client: &mut TestClient, thread: &str, agent: &str) -> Result<Vec<Turn>, Value> {
    client
        .call(
            "subagents/read",
            json!({ "thread_id": thread, "agent_id": agent }),
        )
        .await
        .map(|value| serde_json::from_value(value).unwrap())
}

#[tokio::test]
async fn subagent_read_replays_child_session_and_skips_fork_seed() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    write_child(&home, "thread-1", "ag1", child_run());
    let mut fork = vec![
        EntryKind::Custom {
            kind: "subagent.fork_config".into(),
            data: json!({}),
        },
        message(Role::User, vec![text("parent question")]),
        message(
            Role::Assistant,
            vec![Content::ToolCall(ToolCall {
                id: "call-fork".into(),
                name: "subagent".into(),
                arguments: json!({ "task": "list files", "fork": true }),
                opaque: None,
            })],
        ),
        message(
            Role::Tool,
            vec![Content::ToolResult(ToolResult {
                call_id: "call-fork".into(),
                content: vec![text("Fork started — processing in background")],
                is_error: false,
            })],
        ),
    ];
    fork.extend(child_run());
    write_child(&home, "thread-1", "ag2", fork);

    let mut client = TestClient::new(Server::new(home));
    let expected = [
        "user:list files",
        "thinking:use bash",
        "call:bash",
        "result:false",
        "assistant:found a.txt",
    ];
    let plain = read(&mut client, "thread-1", "ag1").await.unwrap();
    assert_eq!(plain.len(), 1);
    assert_eq!(kinds(&plain), expected);
    assert_eq!(
        kinds(&read(&mut client, "thread-1", "ag2").await.unwrap()),
        expected
    );
    assert!(
        read(&mut client, "thread-1", "ag9")
            .await
            .unwrap()
            .is_empty()
    );
    for (thread, agent) in [("thread-1", "../ag1"), ("..", "ag1"), ("thread-1", "")] {
        let error = read(&mut client, thread, agent).await.unwrap_err();
        assert_eq!(error["code"], -32602, "{thread}/{agent}: {error}");
    }
    client.close().await;
}
