use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};
use tiechui_model::{Content, Message, ModelId, Role, Usage};
use tiechui_protocol::usage::{
    UsageProjectKind, UsageRange, UsageRecordSource, UsageScope, UsageSnapshot, UsageSource,
};
use tiechui_session::{Entry, EntryKind, FORMAT_VERSION, Header, ModelRef};

use super::Server;
use super::tests::TestClient;
use crate::usage::{DEFAULT_USAGE_TTL, LocalDate, UsageScanPaths, UsageService};

const DAY_MS: u64 = 86_400_000;

fn iso_utc_from_ms(ms: u64) -> String {
    let secs = (ms / 1_000) as i64;
    let millis = ms % 1_000;
    let date = LocalDate::from_days_since_epoch(secs.div_euclid(86_400));
    let rem = secs.rem_euclid(86_400);
    let h = rem / 3_600;
    let m = (rem % 3_600) / 60;
    let s = rem % 60;
    format!("{date}T{h:02}:{m:02}:{s:02}.{millis:03}Z")
}

fn write_tiechui_session(
    home: &Path,
    cwd: &Path,
    session_id: &str,
    runtime: Option<&str>,
    created_at: u64,
    entries: &[Entry],
) -> PathBuf {
    fs::create_dir_all(cwd).unwrap();
    let dir = tiechui_session::session_dir(home, cwd).unwrap();
    fs::create_dir_all(&dir).unwrap();
    let path = dir.join(format!("{session_id}.jsonl"));
    let header = Header {
        format_version: FORMAT_VERSION,
        id: session_id.to_owned(),
        cwd: cwd.canonicalize().unwrap(),
        created_at,
        parent_session: None,
        runtime: runtime.map(str::to_owned),
        inline_visuals: false,
        origin: None,
    };
    let mut buf = serde_json::to_string(&header).unwrap();
    buf.push('\n');
    for entry in entries {
        buf.push_str(&serde_json::to_string(entry).unwrap());
        buf.push('\n');
    }
    fs::write(&path, buf).unwrap();
    path
}

fn write_subagent_session(
    home: &Path,
    parent_session_id: &str,
    agent_id: &str,
    cwd: &Path,
    created_at: u64,
    entries: &[Entry],
) -> PathBuf {
    fs::create_dir_all(cwd).unwrap();
    let dir = home
        .join("state")
        .join("subagents")
        .join("sessions")
        .join(parent_session_id);
    fs::create_dir_all(&dir).unwrap();
    let path = dir.join(format!("{agent_id}.jsonl"));
    let header = Header {
        format_version: FORMAT_VERSION,
        id: format!("{parent_session_id}-{agent_id}"),
        cwd: cwd.canonicalize().unwrap(),
        created_at,
        parent_session: None,
        runtime: None,
        inline_visuals: false,
        origin: None,
    };
    let mut buf = serde_json::to_string(&header).unwrap();
    buf.push('\n');
    for entry in entries {
        buf.push_str(&serde_json::to_string(entry).unwrap());
        buf.push('\n');
    }
    fs::write(&path, buf).unwrap();
    path
}

fn user_entry(id: &str, timestamp: u64, text: &str) -> Entry {
    Entry {
        id: id.to_owned(),
        parent_id: None,
        timestamp,
        kind: EntryKind::Message {
            message: Message {
                role: Role::User,
                content: vec![Content::Text {
                    text: text.to_owned(),
                    opaque: None,
                }],
                opaque: None,
            },
            usage: None,
            model: None,
            stop_reason: None,
            reasoning: None,
            details: None,
        },
    }
}

fn usage_entry(
    id: &str,
    parent_id: Option<&str>,
    timestamp: u64,
    model: (&str, &str),
    request_id: Option<&str>,
    usage: Usage,
) -> Entry {
    Entry {
        id: id.to_owned(),
        parent_id: parent_id.map(str::to_owned),
        timestamp,
        kind: EntryKind::Usage {
            usage,
            model: Some(ModelRef {
                provider: model.0.to_owned(),
                model: ModelId(model.1.to_owned()),
            }),
            request_id: request_id.map(str::to_owned),
            prefix: None,
            tail_tokens: None,
        },
    }
}

fn runtime_thread_entry(id: &str, timestamp: u64, ext_id: &str) -> Entry {
    Entry {
        id: id.to_owned(),
        parent_id: None,
        timestamp,
        kind: EntryKind::Custom {
            kind: "runtime.thread".to_owned(),
            data: json!({ "id": ext_id, "turn_end": true }),
        },
    }
}

fn write_bot(
    home: &Path,
    id: &str,
    slug: &str,
    name: &str,
    avatar: Option<&str>,
    now: u64,
) -> PathBuf {
    let dir = home.join("bots").join(slug);
    fs::create_dir_all(&dir).unwrap();
    let disk = json!({
        "id": id,
        "name": name,
        "slug": slug,
        "avatar": avatar,
        "runtime": "chui",
        "model": null,
        "thinking": null,
        "permission_mode": null,
        "chat_session_id": null,
        "sidebar_order": 0,
        "created_at": now,
        "updated_at": now,
    });
    fs::write(dir.join("bot.json"), serde_json::to_vec(&disk).unwrap()).unwrap();
    dir
}

struct ClaudeTurnFixture<'a> {
    session_id: &'a str,
    cwd: &'a Path,
    timestamp_ms: u64,
    request_id: &'a str,
    model: &'a str,
    input: u64,
    output: u64,
    cache_read: u64,
    cache_write: u64,
}

fn write_claude_log(path: &Path, turn: &ClaudeTurnFixture<'_>) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let ts = iso_utc_from_ms(turn.timestamp_ms);
    let lines = [
        json!({
            "type": "user",
            "sessionId": turn.session_id,
            "timestamp": ts,
            "cwd": turn.cwd,
            "message": { "role": "user", "content": format!("External Claude task {}", turn.session_id) }
        }),
        json!({
            "type": "assistant",
            "sessionId": turn.session_id,
            "timestamp": ts,
            "cwd": turn.cwd,
            "requestId": turn.request_id,
            "message": {
                "id": format!("msg-{}", turn.request_id),
                "model": turn.model,
                "usage": {
                    "input_tokens": turn.input,
                    "output_tokens": turn.output,
                    "cache_read_input_tokens": turn.cache_read,
                    "cache_creation_input_tokens": turn.cache_write
                }
            }
        }),
    ];
    let body = lines
        .iter()
        .map(Value::to_string)
        .collect::<Vec<_>>()
        .join("\n")
        + "\n";
    fs::write(path, body).unwrap();
}

struct CodexTurnFixture<'a> {
    session_id: &'a str,
    cwd: &'a Path,
    timestamp_ms: u64,
    model: &'a str,
    total_input: u64,
    cached_input: u64,
    output: u64,
    reasoning: u64,
}

fn write_codex_log(path: &Path, turn: &CodexTurnFixture<'_>) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let ts = iso_utc_from_ms(turn.timestamp_ms);
    let lines = [
        json!({
            "timestamp": ts,
            "type": "session_meta",
            "payload": { "id": turn.session_id, "cwd": turn.cwd }
        }),
        json!({
            "timestamp": ts,
            "type": "turn_context",
            "payload": { "turn_id": "turn-1", "model": turn.model }
        }),
        json!({
            "timestamp": ts,
            "type": "event_msg",
            "payload": {
                "type": "token_count",
                "info": {
                    "total_token_usage": {
                        "input_tokens": turn.total_input,
                        "cached_input_tokens": turn.cached_input,
                        "output_tokens": turn.output,
                        "reasoning_output_tokens": turn.reasoning
                    }
                }
            }
        }),
    ];
    let body = lines
        .iter()
        .map(Value::to_string)
        .collect::<Vec<_>>()
        .join("\n")
        + "\n";
    fs::write(path, body).unwrap();
}

#[tokio::test]
async fn usage_snapshot_and_refresh_over_rpc_cover_dedup_scopes_sources_ranges_and_ttl() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    let claude_dir = tmp.path().join("claude");
    let codex_dir = tmp.path().join("codex");
    let project = tmp.path().join("alpha-repo");
    let ext_docs = tmp.path().join("ext-docs");
    let ext_infra = tmp.path().join("ext-infra");
    fs::create_dir_all(&project).unwrap();
    fs::create_dir_all(&ext_docs).unwrap();
    fs::create_dir_all(&ext_infra).unwrap();

    let now = tiechui_session::now_ms();
    let ts_recent = now - 60_000;
    let ts_15d = now - 15 * DAY_MS;
    let ts_55d = now - 55 * DAY_MS;
    let ts_120d = now - 120 * DAY_MS;

    let native_path = write_tiechui_session(
        &home,
        &project,
        "sess-native-rpc",
        None,
        ts_recent,
        &[
            user_entry("u1", ts_recent, "Build usage RPC"),
            usage_entry(
                "r1",
                Some("u1"),
                ts_recent + 100,
                ("anthropic", "claude-sonnet-4-5"),
                None,
                Usage {
                    input: 1_000,
                    output: 50,
                    cache_read: 4_000,
                    cache_write: 500,
                    partial: true,
                    ..Usage::default()
                },
            ),
            usage_entry(
                "r2",
                Some("r1"),
                ts_recent + 200,
                ("anthropic", "claude-sonnet-4-5"),
                Some("r1"),
                Usage {
                    input: 1_000,
                    output: 400,
                    cache_read: 4_000,
                    cache_write: 500,
                    cost_nano_usd: Some(40_000_000),
                    ..Usage::default()
                },
            ),
        ],
    );
    tiechui_session::update_meta(&native_path, |m| {
        m.title = Some("Usage RPC Wiring".into());
    })
    .unwrap();
    write_subagent_session(
        &home,
        "sess-native-rpc",
        "child-1",
        &project,
        ts_recent + 300,
        &[usage_entry(
            "sub1",
            None,
            ts_recent + 300,
            ("anthropic", "claude-sonnet-4-5"),
            None,
            Usage {
                input: 500,
                output: 200,
                cache_read: 1_000,
                cache_write: 0,
                ..Usage::default()
            },
        )],
    );

    let bot_dir = write_bot(&home, "bot-ops", "ops-bot", "Ops Bot", Some("🤖"), now);
    write_tiechui_session(
        &home,
        &bot_dir,
        "sess-bot-rpc",
        None,
        ts_15d,
        &[
            user_entry("bu1", ts_15d, "Nightly audit"),
            usage_entry(
                "bu2",
                Some("bu1"),
                ts_15d + 100,
                ("anthropic", "claude-haiku-4-5"),
                None,
                Usage {
                    input: 800,
                    output: 300,
                    cache_read: 2_000,
                    cache_write: 100,
                    ..Usage::default()
                },
            ),
        ],
    );

    write_tiechui_session(
        &home,
        &project,
        "sess-tc-claude",
        Some("claude"),
        ts_recent - 10_000,
        &[
            user_entry("cu1", ts_recent - 10_000, "Inspect schema"),
            runtime_thread_entry("cr1", ts_recent - 9_000, "claude-linked-rpc"),
            usage_entry(
                "cu2",
                Some("cu1"),
                ts_recent - 8_000,
                ("claude", "claude-sonnet-4-5"),
                None,
                Usage {
                    input: 2_000,
                    output: 500,
                    cache_read: 8_000,
                    cache_write: 1_000,
                    ..Usage::default()
                },
            ),
        ],
    );
    write_claude_log(
        &claude_dir.join("projects/alpha/claude-linked-rpc.jsonl"),
        &ClaudeTurnFixture {
            session_id: "claude-linked-rpc",
            cwd: &project,
            timestamp_ms: ts_recent - 8_000,
            request_id: "req-linked",
            model: "claude-sonnet-4-5-20250929",
            input: 2_000,
            output: 500,
            cache_read: 8_000,
            cache_write: 1_000,
        },
    );

    write_tiechui_session(
        &home,
        &project,
        "sess-tc-codex",
        Some("codex"),
        ts_recent - 20_000,
        &[
            user_entry("xu1", ts_recent - 20_000, "Refactor parser"),
            runtime_thread_entry("xr1", ts_recent - 19_000, "codex-linked-rpc"),
            usage_entry(
                "xu2",
                Some("xu1"),
                ts_recent - 18_000,
                ("codex", "gpt-5.3-codex"),
                None,
                Usage {
                    input: 3_000,
                    output: 700,
                    cache_read: 6_000,
                    cache_write: 0,
                    reasoning: 250,
                    ..Usage::default()
                },
            ),
        ],
    );
    write_codex_log(
        &codex_dir.join("sessions/2026/12/03/rollout-linked.jsonl"),
        &CodexTurnFixture {
            session_id: "codex-linked-rpc",
            cwd: &project,
            timestamp_ms: ts_recent - 18_000,
            model: "gpt-5.3-codex",
            total_input: 9_000,
            cached_input: 6_000,
            output: 700,
            reasoning: 250,
        },
    );

    write_tiechui_session(
        &home,
        &project,
        "sess-tc-agy",
        Some("agy"),
        ts_55d,
        &[
            user_entry("au1", ts_55d, "Antigravity pass"),
            usage_entry(
                "au2",
                Some("au1"),
                ts_55d + 100,
                ("agy", "gemini-2.5-pro"),
                None,
                Usage {
                    input: 1_500,
                    output: 400,
                    cache_read: 3_000,
                    cache_write: 0,
                    ..Usage::default()
                },
            ),
        ],
    );

    write_claude_log(
        &claude_dir.join("transcripts/claude-ext-rpc.jsonl"),
        &ClaudeTurnFixture {
            session_id: "claude-ext-rpc",
            cwd: &ext_docs,
            timestamp_ms: ts_recent - 5_000,
            request_id: "req-ext-1",
            model: "claude-sonnet-4-5-20250929",
            input: 1_200,
            output: 600,
            cache_read: 5_000,
            cache_write: 800,
        },
    );

    write_codex_log(
        &codex_dir.join("sessions/2026/08/01/rollout-ext-old.jsonl"),
        &CodexTurnFixture {
            session_id: "codex-ext-old",
            cwd: &ext_infra,
            timestamp_ms: ts_120d,
            model: "gpt-5.3-codex",
            total_input: 10_000,
            cached_input: 6_000,
            output: 900,
            reasoning: 200,
        },
    );

    let paths = UsageScanPaths::new(home.clone(), Some(claude_dir.clone()), Some(codex_dir));
    let usage_service = Arc::new(UsageService::with_ttl(paths, DEFAULT_USAGE_TTL));
    let server = Server::with_usage(home, usage_service.clone());
    let mut client = TestClient::new(server);

    let removed_err = client
        .call("usage/set_external_scan", json!({ "enabled": false }))
        .await
        .unwrap_err();
    assert_eq!(removed_err["code"], -32601);

    let bad_params_err = client
        .call("usage/snapshot", json!({ "source": "opencode" }))
        .await
        .unwrap_err();
    assert_eq!(bad_params_err["code"], -32602);

    let tiechui_30d: UsageSnapshot = client
        .call_ok(
            "usage/snapshot",
            json!({ "source": "all", "scope": "tiechui", "range": "30d" }),
        )
        .await;
    assert_eq!(tiechui_30d.source, UsageSource::All);
    assert_eq!(tiechui_30d.scope, UsageScope::Tiechui);
    assert_eq!(tiechui_30d.range, UsageRange::Days30);
    assert_eq!(tiechui_30d.summary.sessions, 4);
    assert_eq!(tiechui_30d.summary.turns, 5);
    assert_eq!(
        tiechui_30d.summary.tokens.input,
        1_000 + 500 + 800 + 2_000 + 3_000
    );
    assert_eq!(
        tiechui_30d.summary.tokens.output,
        400 + 200 + 300 + 500 + 700
    );
    assert_eq!(
        tiechui_30d.summary.tokens.cache_read,
        4_000 + 1_000 + 2_000 + 8_000 + 6_000
    );
    assert_eq!(tiechui_30d.summary.tokens.cache_write, 500 + 100 + 1_000);
    assert_eq!(tiechui_30d.heatmap.len(), 42);
    assert_eq!(tiechui_30d.daily.len(), 30);

    let native_recent = tiechui_30d
        .recent_sessions
        .iter()
        .find(|s| s.session_id.as_deref() == Some("sess-native-rpc"))
        .unwrap();
    assert_eq!(native_recent.title, "Usage RPC Wiring");
    assert_eq!(native_recent.turns, 2);
    assert_eq!(native_recent.tokens.input, 1_500);
    assert_eq!(native_recent.tokens.output, 600);
    assert_eq!(native_recent.tokens.cache_read, 5_000);

    let bot_row = tiechui_30d
        .by_project
        .iter()
        .find(|p| p.kind == UsageProjectKind::Bot)
        .unwrap();
    assert_eq!(bot_row.name, "Ops Bot");
    assert_eq!(bot_row.avatar.as_deref(), Some("🤖"));

    let all_30d: UsageSnapshot = client.call_ok("usage/snapshot", json!({})).await;
    assert_eq!(all_30d.source, UsageSource::All);
    assert_eq!(all_30d.scope, UsageScope::All);
    assert_eq!(all_30d.range, UsageRange::Days30);
    assert_eq!(all_30d.scanned_at, tiechui_30d.scanned_at);
    assert_eq!(all_30d.summary.sessions, tiechui_30d.summary.sessions + 1);
    assert_eq!(all_30d.summary.turns, tiechui_30d.summary.turns + 1);
    assert_eq!(
        all_30d.summary.tokens.input,
        tiechui_30d.summary.tokens.input + 1_200
    );
    assert_eq!(
        all_30d.summary.tokens.output,
        tiechui_30d.summary.tokens.output + 600
    );
    assert_eq!(
        all_30d.summary.tokens.cache_read,
        tiechui_30d.summary.tokens.cache_read + 5_000
    );
    assert_eq!(
        all_30d.summary.tokens.cache_write,
        tiechui_30d.summary.tokens.cache_write + 800
    );
    assert!(all_30d.summary.tokens.total > tiechui_30d.summary.tokens.total);

    let claude_all: UsageSnapshot = client
        .call_ok(
            "usage/snapshot",
            json!({ "source": "claude", "scope": "all", "range": "30d" }),
        )
        .await;
    assert_eq!(claude_all.summary.sessions, 2);
    assert_eq!(claude_all.summary.tokens.input, 2_000 + 1_200);
    assert!(
        claude_all
            .recent_sessions
            .iter()
            .all(|s| s.source == UsageRecordSource::Claude)
    );

    let claude_tiechui: UsageSnapshot = client
        .call_ok(
            "usage/snapshot",
            json!({ "source": "claude", "scope": "tiechui", "range": "30d" }),
        )
        .await;
    assert_eq!(claude_tiechui.summary.sessions, 1);
    assert_eq!(claude_tiechui.summary.tokens.input, 2_000);

    let codex_all_time: UsageSnapshot = client
        .call_ok(
            "usage/snapshot",
            json!({ "source": "codex", "scope": "all", "range": "all" }),
        )
        .await;
    assert_eq!(codex_all_time.summary.sessions, 2);
    assert_eq!(codex_all_time.summary.tokens.input, 3_000 + 4_000);
    assert_eq!(codex_all_time.summary.tokens.cache_read, 6_000 + 6_000);

    let tiechui_only_src: UsageSnapshot = client
        .call_ok(
            "usage/snapshot",
            json!({ "source": "tiechui", "scope": "all", "range": "30d" }),
        )
        .await;
    assert_eq!(tiechui_only_src.summary.sessions, 2);
    assert!(
        tiechui_only_src
            .recent_sessions
            .iter()
            .all(|s| s.source == UsageRecordSource::Tiechui)
    );

    let agy_90d: UsageSnapshot = client
        .call_ok(
            "usage/snapshot",
            json!({ "source": "agy", "scope": "tiechui", "range": "90d" }),
        )
        .await;
    assert_eq!(agy_90d.summary.sessions, 1);
    assert_eq!(agy_90d.summary.tokens.input, 1_500);

    let r_7d: UsageSnapshot = client
        .call_ok(
            "usage/snapshot",
            json!({ "source": "all", "scope": "all", "range": "7d" }),
        )
        .await;
    let r_90d: UsageSnapshot = client
        .call_ok(
            "usage/snapshot",
            json!({ "source": "all", "scope": "all", "range": "90d" }),
        )
        .await;
    let r_all: UsageSnapshot = client
        .call_ok(
            "usage/snapshot",
            json!({ "source": "all", "scope": "all", "range": "all" }),
        )
        .await;
    assert_eq!(r_7d.daily.len(), 7);
    assert_eq!(r_7d.summary.sessions, 4);
    assert_eq!(all_30d.summary.sessions, 5);
    assert_eq!(r_90d.daily.len(), 90);
    assert_eq!(r_90d.summary.sessions, 6);
    assert_eq!(r_all.summary.sessions, 7);

    let initial_stats = usage_service.last_scan_stats().unwrap();
    write_claude_log(
        &claude_dir.join("transcripts/claude-ext-new.jsonl"),
        &ClaudeTurnFixture {
            session_id: "claude-ext-new",
            cwd: &ext_docs,
            timestamp_ms: now - 1_000,
            request_id: "req-ext-new",
            model: "claude-sonnet-4-5-20250929",
            input: 900,
            output: 300,
            cache_read: 2_000,
            cache_write: 0,
        },
    );

    let cached_snap: UsageSnapshot = client
        .call_ok(
            "usage/snapshot",
            json!({ "source": "all", "scope": "all", "range": "30d" }),
        )
        .await;
    assert_eq!(cached_snap.scanned_at, all_30d.scanned_at);
    assert_eq!(cached_snap.summary.sessions, all_30d.summary.sessions);
    assert_eq!(cached_snap.summary.tokens, all_30d.summary.tokens);
    assert_eq!(usage_service.last_scan_stats().unwrap(), initial_stats);

    let refreshed: UsageSnapshot = client
        .call_ok(
            "usage/refresh",
            json!({ "source": "all", "scope": "all", "range": "30d" }),
        )
        .await;
    assert!(refreshed.scanned_at >= all_30d.scanned_at);
    assert_eq!(refreshed.summary.sessions, all_30d.summary.sessions + 1);
    assert_eq!(
        refreshed.summary.tokens.input,
        all_30d.summary.tokens.input + 900
    );
    assert_eq!(
        refreshed.summary.tokens.output,
        all_30d.summary.tokens.output + 300
    );
    assert_eq!(
        refreshed.summary.tokens.cache_read,
        all_30d.summary.tokens.cache_read + 2_000
    );
    let refreshed_stats = usage_service.last_scan_stats().unwrap();
    assert_eq!(refreshed_stats.files_scanned, 1);
    assert_eq!(refreshed_stats.cache_hits, initial_stats.files_discovered);

    client.close().await;
}

#[tokio::test]
async fn usage_snapshot_auto_rescans_after_ttl_expiry_and_omits_host_id_on_wire() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    let project = tmp.path().join("ttl-repo");
    fs::create_dir_all(&project).unwrap();

    let now = tiechui_session::now_ms();
    write_tiechui_session(
        &home,
        &project,
        "sess-ttl-1",
        None,
        now - 2_000,
        &[usage_entry(
            "e1",
            None,
            now - 2_000,
            ("anthropic", "claude-sonnet-4-5"),
            None,
            Usage {
                input: 1_000,
                output: 200,
                cache_read: 500,
                cache_write: 0,
                ..Usage::default()
            },
        )],
    );

    let paths = UsageScanPaths::new(home.clone(), None, None);
    let service = Arc::new(UsageService::with_ttl(paths, Duration::from_millis(25)));
    let server = Server::with_usage(home.clone(), service);
    let mut client = TestClient::new(server);

    let raw_first: Value = client
        .call_ok(
            "usage/snapshot",
            json!({ "source": "all", "scope": "tiechui", "range": "7d" }),
        )
        .await;
    assert!(raw_first.get("host_id").is_none());
    let first: UsageSnapshot = serde_json::from_value(raw_first).unwrap();
    assert_eq!(first.summary.sessions, 1);
    assert_eq!(first.summary.tokens.input, 1_000);

    write_tiechui_session(
        &home,
        &project,
        "sess-ttl-2",
        None,
        now - 1_000,
        &[usage_entry(
            "e2",
            None,
            now - 1_000,
            ("anthropic", "claude-sonnet-4-5"),
            None,
            Usage {
                input: 2_500,
                output: 400,
                cache_read: 1_000,
                cache_write: 0,
                ..Usage::default()
            },
        )],
    );

    tokio::time::sleep(Duration::from_millis(40)).await;

    let second: UsageSnapshot = client
        .call_ok(
            "usage/snapshot",
            json!({ "source": "all", "scope": "tiechui", "range": "7d" }),
        )
        .await;
    assert!(second.scanned_at > first.scanned_at);
    assert_eq!(second.summary.sessions, 2);
    assert_eq!(second.summary.tokens.input, 3_500);

    client.close().await;
}
