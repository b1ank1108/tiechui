use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::{Value, json};
use tiechui_model::{Content, Message, ModelId, Role, Usage};
use tiechui_session::{Entry, EntryKind, FORMAT_VERSION, Header, ModelRef, SessionStore};
use tokio_util::sync::CancellationToken;

use super::*;

fn approx_eq(actual: f64, expected: f64) {
    let diff = (actual - expected).abs();
    assert!(
        diff < 1e-6,
        "expected {expected}, got {actual} (diff={diff})"
    );
}

fn ts_days_ago(base_ms: u64, days_ago: u64) -> u64 {
    base_ms - days_ago * 86_400_000
}

const NOW_MS: u64 = 1_796_299_200_000;

fn write_raw_tiechui_session(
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

fn usage_entry_raw(
    id: &str,
    parent_id: Option<&str>,
    timestamp: u64,
    provider: &str,
    model_id: &str,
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
                provider: provider.to_owned(),
                model: ModelId(model_id.to_owned()),
            }),
            request_id: request_id.map(str::to_owned),
            prefix: None,
            tail_tokens: None,
        },
    }
}

fn user_message_entry(id: &str, parent_id: Option<&str>, timestamp: u64, text: &str) -> Entry {
    Entry {
        id: id.to_owned(),
        parent_id: parent_id.map(str::to_owned),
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

fn runtime_thread_entry(id: &str, parent_id: Option<&str>, timestamp: u64, ext_id: &str) -> Entry {
    Entry {
        id: id.to_owned(),
        parent_id: parent_id.map(str::to_owned),
        timestamp,
        kind: EntryKind::Custom {
            kind: "runtime.thread".to_owned(),
            data: json!({ "id": ext_id, "turn_end": true }),
        },
    }
}

fn write_bot(home: &Path, id: &str, slug: &str, name: &str, avatar: Option<&str>) -> PathBuf {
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
        "created_at": NOW_MS,
        "updated_at": NOW_MS,
    });
    fs::write(dir.join("bot.json"), serde_json::to_vec(&disk).unwrap()).unwrap();
    dir
}

#[test]
fn tiechui_native_request_id_dedup_and_meta_title() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    let project = tmp.path().join("alpha-app");
    let t1 = ts_days_ago(NOW_MS, 1);

    let entries = vec![
        user_message_entry("u1", None, t1, "Implement usage analytics"),
        usage_entry_raw(
            "e1",
            Some("u1"),
            t1 + 100,
            "anthropic",
            "anthropic/claude-sonnet-4-5",
            None,
            Usage {
                input: 1_000,
                output: 50,
                cache_read: 5_000,
                cache_write: 500,
                reasoning: 20,
                cache_write_1h: 0,
                cost_nano_usd: None,
                partial: true,
            },
        ),
        usage_entry_raw(
            "e2",
            Some("e1"),
            t1 + 400,
            "anthropic",
            "anthropic/claude-sonnet-4-5",
            Some("e1"),
            Usage {
                input: 1_000,
                output: 400,
                cache_read: 5_000,
                cache_write: 500,
                reasoning: 150,
                cache_write_1h: 0,
                cost_nano_usd: Some(50_000_000),
                partial: false,
            },
        ),
        usage_entry_raw(
            "e3",
            Some("e2"),
            t1 + 900,
            "anthropic",
            "anthropic/claude-sonnet-4-5",
            None,
            Usage {
                input: 2_000,
                output: 600,
                cache_read: 0,
                cache_write: 1_000,
                reasoning: 0,
                cache_write_1h: 0,
                cost_nano_usd: None,
                partial: false,
            },
        ),
    ];

    let session_path =
        write_raw_tiechui_session(&home, &project, "sess-native-1", None, t1, &entries);
    tiechui_session::update_meta(&session_path, |m| {
        m.title = Some("Custom Renamed Session".into());
    })
    .unwrap();

    let paths = UsageScanPaths::new(home, None, None);
    let (corpus, _stats) = scan_all(&paths);
    let snap = aggregate(
        &corpus,
        UsageQueryParams {
            source: UsageSource::All,
            scope: UsageScope::Tiechui,
            range: UsageRange::Days7,
        },
        NOW_MS,
        NOW_MS,
    );

    assert_eq!(snap.summary.sessions, 1);
    assert_eq!(snap.summary.turns, 2);
    assert_eq!(snap.summary.zero_cache_read_turns, 1);
    approx_eq(snap.summary.zero_cache_read_rate.unwrap(), 0.5);

    assert_eq!(snap.summary.tokens.input, 3_000);
    assert_eq!(snap.summary.tokens.output, 1_000);
    assert_eq!(snap.summary.tokens.cache_read, 5_000);
    assert_eq!(snap.summary.tokens.cache_write, 1_500);
    assert_eq!(snap.summary.tokens.reasoning, 150);
    assert_eq!(snap.summary.tokens.total, 3_000 + 1_000 + 5_000 + 1_500);

    approx_eq(snap.summary.cache_reuse_rate.unwrap(), 5_000.0 / 8_000.0);
    approx_eq(
        snap.summary.overview_cache_ratio.unwrap(),
        6_500.0 / 9_500.0,
    );

    approx_eq(snap.summary.cost_usd.unwrap(), 0.05 + 0.01875);

    assert_eq!(snap.recent_sessions.len(), 1);
    let recent = &snap.recent_sessions[0];
    assert_eq!(recent.title, "Custom Renamed Session");
    assert_eq!(recent.session_id.as_deref(), Some("sess-native-1"));
    assert!(recent.session_path.is_some());
    assert!(!recent.external_cli);
    assert_eq!(recent.project_name, "alpha-app");
    assert_eq!(recent.project_kind, UsageProjectKind::Project);
}

#[test]
fn tiechui_bots_worktrees_and_subagents_merge_accurately() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    let project = tmp.path().join("tiechui-desktop");
    let wt_project = project
        .join(".tiechui")
        .join("worktrees")
        .join("feat-usage");
    let wt_bot = project.join(".tiechui").join("worktrees").join("bot-task");
    fs::create_dir_all(&wt_project).unwrap();
    fs::create_dir_all(&wt_bot).unwrap();

    let owl_dir = write_bot(&home, "bot-owl", "oncall", "值班助手", Some("mascot:owl"));
    let _fox_dir = write_bot(&home, "bot-fox", "release", "发布管家", Some("mascot:fox"));

    let wt_dir = home.join("worktrees");
    fs::create_dir_all(&wt_dir).unwrap();
    let registry = json!({
        "version": 1,
        "worktrees": [
            {
                "name": "feat-usage",
                "path": wt_project.canonicalize().unwrap(),
                "project_root": project.canonicalize().unwrap(),
                "branch": "tiechui/feat-usage",
                "base_branch": "main",
                "created_at": NOW_MS
            },
            {
                "name": "bot-task",
                "path": wt_bot.canonicalize().unwrap(),
                "project_root": project.canonicalize().unwrap(),
                "branch": "tiechui/bot-task",
                "base_branch": "main",
                "created_at": NOW_MS,
                "owner_bot_id": "bot-owl"
            }
        ]
    });
    fs::write(
        wt_dir.join("registry.json"),
        serde_json::to_vec(&registry).unwrap(),
    )
    .unwrap();

    let t = ts_days_ago(NOW_MS, 0);

    write_raw_tiechui_session(
        &home,
        &wt_project,
        "sess-wt-parent",
        None,
        t,
        &[usage_entry_raw(
            "p1",
            None,
            t,
            "anthropic",
            "anthropic/claude-sonnet-4-5",
            None,
            Usage {
                input: 1_000,
                output: 500,
                cache_read: 4_000,
                cache_write: 0,
                ..Usage::default()
            },
        )],
    );
    write_subagent_session(
        &home,
        "sess-wt-parent",
        "ag1",
        &wt_project,
        t + 100,
        &[usage_entry_raw(
            "s1",
            None,
            t + 100,
            "anthropic",
            "anthropic/claude-haiku-4-5",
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
    write_subagent_session(
        &home,
        "missing-parent-id",
        "ag-orphan",
        &project,
        t + 150,
        &[usage_entry_raw(
            "o1",
            None,
            t + 150,
            "anthropic",
            "anthropic/claude-haiku-4-5",
            None,
            Usage {
                input: 300,
                output: 100,
                cache_read: 0,
                cache_write: 0,
                ..Usage::default()
            },
        )],
    );

    write_raw_tiechui_session(
        &home,
        &owl_dir,
        "sess-bot-main",
        None,
        t + 200,
        &[usage_entry_raw(
            "b1",
            None,
            t + 200,
            "anthropic",
            "anthropic/claude-sonnet-4-5",
            None,
            Usage {
                input: 2_000,
                output: 800,
                cache_read: 8_000,
                cache_write: 0,
                ..Usage::default()
            },
        )],
    );
    let extra_bot_session = write_raw_tiechui_session(
        &home,
        &owl_dir,
        "sess-bot-extra",
        Some("agy"),
        t + 300,
        &[usage_entry_raw(
            "bg1",
            None,
            t + 300,
            "agy",
            "gemini-2.5-pro",
            None,
            Usage {
                input: 1_500,
                output: 400,
                cache_read: 3_000,
                cache_write: 0,
                ..Usage::default()
            },
        )],
    );
    tiechui_session::update_meta(&extra_bot_session, |m| {
        m.title = Some("值班附加会话".into());
    })
    .unwrap();
    write_raw_tiechui_session(
        &home,
        &wt_bot,
        "sess-bot-wt",
        None,
        t + 400,
        &[usage_entry_raw(
            "bw1",
            None,
            t + 400,
            "anthropic",
            "anthropic/claude-sonnet-4-5",
            None,
            Usage {
                input: 400,
                output: 100,
                cache_read: 600,
                cache_write: 0,
                ..Usage::default()
            },
        )],
    );

    let paths = UsageScanPaths::new(home, None, None);
    let (corpus, _stats) = scan_all(&paths);
    let snap = aggregate(
        &corpus,
        UsageQueryParams {
            source: UsageSource::All,
            scope: UsageScope::Tiechui,
            range: UsageRange::Days7,
        },
        NOW_MS,
        NOW_MS,
    );

    assert_eq!(snap.summary.sessions, 5);
    assert_eq!(snap.summary.turns, 6);

    assert_eq!(snap.by_project.len(), 2);
    let bot_row = snap
        .by_project
        .iter()
        .find(|p| p.kind == UsageProjectKind::Bot)
        .unwrap();
    assert_eq!(bot_row.name, "值班助手");
    assert_eq!(bot_row.avatar.as_deref(), Some("mascot:owl"));
    assert_eq!(bot_row.sessions, 3);
    assert_eq!(bot_row.turns, 3);
    assert_eq!(bot_row.tokens.input, 2_000 + 1_500 + 400);

    let proj_row = snap
        .by_project
        .iter()
        .find(|p| p.kind == UsageProjectKind::Project)
        .unwrap();
    assert_eq!(proj_row.name, "tiechui-desktop");
    assert_eq!(proj_row.sessions, 2);
    assert_eq!(proj_row.turns, 3);
    assert_eq!(proj_row.tokens.input, 1_000 + 500 + 300);

    let parent_recent = snap
        .recent_sessions
        .iter()
        .find(|s| s.session_id.as_deref() == Some("sess-wt-parent"))
        .unwrap();
    assert_eq!(parent_recent.turns, 2);
    assert_eq!(parent_recent.tokens.input, 1_500);
    assert_eq!(parent_recent.tokens.output, 700);
    assert_eq!(parent_recent.tokens.cache_read, 5_000);

    let agy_snap = aggregate(
        &corpus,
        UsageQueryParams {
            source: UsageSource::Agy,
            scope: UsageScope::Tiechui,
            range: UsageRange::Days7,
        },
        NOW_MS,
        NOW_MS,
    );
    assert_eq!(agy_snap.summary.sessions, 1);
    assert_eq!(agy_snap.summary.turns, 1);
    assert_eq!(agy_snap.summary.tokens.input, 1_500);
}

#[test]
fn external_claude_codex_parsing_and_cross_source_runtime_thread_dedup() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    let claude_dir = tmp.path().join("claude");
    let codex_dir = tmp.path().join("codex");
    let project = tmp.path().join("workspace-repo");
    fs::create_dir_all(&project).unwrap();

    let t_str_1 = "2026-12-03T10:00:00Z";
    let t_str_2 = "2026-12-03T10:05:00Z";
    let t_str_3 = "2026-12-03T10:10:00Z";
    let t_ms = parse_iso8601_to_unix_ms(t_str_1).unwrap();

    write_raw_tiechui_session(
        &home,
        &project,
        "tc-claude-1",
        Some("claude"),
        t_ms,
        &[
            runtime_thread_entry("rt1", None, t_ms, "claude-linked-1"),
            usage_entry_raw(
                "cu1",
                Some("rt1"),
                t_ms + 1_000,
                "claude",
                "claude-opus-4-6",
                None,
                Usage {
                    input: 4_000,
                    output: 1_000,
                    cache_read: 20_000,
                    cache_write: 2_000,
                    cache_write_1h: 500,
                    ..Usage::default()
                },
            ),
        ],
    );

    write_raw_tiechui_session(
        &home,
        &project,
        "tc-codex-1",
        Some("codex"),
        t_ms,
        &[
            runtime_thread_entry("rt2", None, t_ms, "codex-linked-1"),
            usage_entry_raw(
                "xu1",
                Some("rt2"),
                t_ms + 2_000,
                "codex",
                "gpt-5.3-codex",
                None,
                Usage {
                    input: 3_000,
                    output: 1_200,
                    cache_read: 9_000,
                    cache_write: 0,
                    reasoning: 400,
                    ..Usage::default()
                },
            ),
        ],
    );

    let claude_proj_dir = claude_dir.join("projects").join("workspace-repo");
    fs::create_dir_all(&claude_proj_dir).unwrap();
    let linked_claude_log = format!(
        "{}\n",
        json!({
            "type": "assistant",
            "sessionId": "claude-linked-1",
            "timestamp": t_str_1,
            "cwd": project,
            "requestId": "req-linked",
            "message": {
                "id": "msg-linked",
                "model": "claude-opus-4-6",
                "usage": {
                    "input_tokens": 4_000,
                    "output_tokens": 1_000,
                    "cache_read_input_tokens": 20_000,
                    "cache_creation_input_tokens": 2_000
                }
            }
        })
    );
    fs::write(
        claude_proj_dir.join("claude-linked-1.jsonl"),
        linked_claude_log,
    )
    .unwrap();

    let claude_transcripts_dir = claude_dir.join("transcripts");
    fs::create_dir_all(&claude_transcripts_dir).unwrap();
    let unlinked_claude_lines = [
        json!({
            "type": "user",
            "sessionId": "claude-ext-1",
            "timestamp": t_str_1,
            "cwd": "/tmp/docs-site",
            "message": { "role": "user", "content": "Refactor deployment handbook" }
        }),
        json!({
            "type": "assistant",
            "sessionId": "claude-ext-1",
            "timestamp": t_str_1,
            "cwd": "/tmp/docs-site",
            "requestId": "req-1",
            "message": {
                "id": "msg-1",
                "model": "claude-sonnet-4-5-20250929",
                "usage": {
                    "input_tokens": 1_000,
                    "output_tokens": 100,
                    "cache_read_input_tokens": 10_000,
                    "cache_creation_input_tokens": 4_000,
                    "cache_creation": {
                        "ephemeral_5m_input_tokens": 3_000,
                        "ephemeral_1h_input_tokens": 1_000
                    }
                }
            }
        }),
        json!({
            "type": "assistant",
            "sessionId": "claude-ext-1",
            "timestamp": t_str_2,
            "cwd": "/tmp/docs-site",
            "requestId": "req-1",
            "message": {
                "id": "msg-1",
                "model": "claude-sonnet-4-5-20250929",
                "usage": {
                    "input_tokens": 1_000,
                    "output_tokens": 800,
                    "cache_read_input_tokens": 10_000,
                    "cache_creation_input_tokens": 4_000,
                    "cache_creation": {
                        "ephemeral_5m_input_tokens": 3_000,
                        "ephemeral_1h_input_tokens": 1_000
                    }
                }
            }
        }),
    ];
    fs::write(
        claude_transcripts_dir.join("claude-ext-1.jsonl"),
        unlinked_claude_lines
            .iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\n")
            + "\n",
    )
    .unwrap();

    let codex_sess_dir = codex_dir
        .join("sessions")
        .join("2026")
        .join("12")
        .join("03");
    fs::create_dir_all(&codex_sess_dir).unwrap();
    let linked_codex_lines = [
        json!({
            "timestamp": t_str_1,
            "type": "session_meta",
            "payload": { "id": "codex-linked-1", "cwd": project }
        }),
        json!({
            "timestamp": t_str_1,
            "type": "turn_context",
            "payload": { "turn_id": "turn-1", "model": "gpt-5.3-codex" }
        }),
        json!({
            "timestamp": t_str_1,
            "type": "event_msg",
            "payload": {
                "type": "token_count",
                "info": {
                    "total_token_usage": {
                        "input_tokens": 12_000,
                        "cached_input_tokens": 9_000,
                        "output_tokens": 1_200,
                        "reasoning_output_tokens": 400
                    }
                }
            }
        }),
    ];
    fs::write(
        codex_sess_dir.join("rollout-linked.jsonl"),
        linked_codex_lines
            .iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\n")
            + "\n",
    )
    .unwrap();

    let unlinked_codex_lines = [
        json!({
            "timestamp": t_str_1,
            "type": "session_meta",
            "payload": { "id": "codex-ext-1", "cwd": "/tmp/infra-scripts" }
        }),
        json!({
            "timestamp": t_str_1,
            "type": "turn_context",
            "payload": { "turn_id": "t-1", "model": "gpt-5.3-codex" }
        }),
        json!({
            "timestamp": t_str_1,
            "type": "event_msg",
            "payload": { "type": "token_count", "info": null }
        }),
        json!({
            "timestamp": t_str_1,
            "type": "event_msg",
            "payload": {
                "type": "token_count",
                "info": {
                    "total_token_usage": {
                        "input_tokens": 10_000,
                        "cached_input_tokens": 6_000,
                        "output_tokens": 1_000,
                        "reasoning_output_tokens": 300
                    }
                }
            }
        }),
        json!({
            "timestamp": t_str_2,
            "type": "event_msg",
            "payload": {
                "type": "token_count",
                "info": {
                    "total_token_usage": {
                        "input_tokens": 10_000,
                        "cached_input_tokens": 6_000,
                        "output_tokens": 1_000,
                        "reasoning_output_tokens": 300
                    }
                }
            }
        }),
        json!({
            "timestamp": t_str_3,
            "type": "event_msg",
            "payload": {
                "type": "token_count",
                "info": {
                    "total_token_usage": {
                        "input_tokens": 15_000,
                        "cached_input_tokens": 10_000,
                        "output_tokens": 1_500,
                        "reasoning_output_tokens": 400
                    }
                }
            }
        }),
    ];
    fs::write(
        codex_sess_dir.join("rollout-ext-1.jsonl"),
        unlinked_codex_lines
            .iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\n")
            + "\n",
    )
    .unwrap();

    let paths = UsageScanPaths::new(home, Some(claude_dir), Some(codex_dir));
    let (corpus, _stats) = scan_all(&paths);

    let tiechui_snap = aggregate(
        &corpus,
        UsageQueryParams {
            source: UsageSource::All,
            scope: UsageScope::Tiechui,
            range: UsageRange::Days7,
        },
        NOW_MS,
        NOW_MS,
    );
    assert_eq!(tiechui_snap.summary.sessions, 2);
    assert_eq!(tiechui_snap.summary.turns, 2);
    assert_eq!(tiechui_snap.summary.tokens.input, 4_000 + 3_000);
    assert_eq!(tiechui_snap.summary.tokens.output, 1_000 + 1_200);
    assert_eq!(tiechui_snap.summary.tokens.cache_read, 20_000 + 9_000);
    assert_eq!(tiechui_snap.summary.tokens.cache_write, 2_000);

    let all_snap = aggregate(
        &corpus,
        UsageQueryParams {
            source: UsageSource::All,
            scope: UsageScope::All,
            range: UsageRange::Days7,
        },
        NOW_MS,
        NOW_MS,
    );
    assert_eq!(all_snap.summary.sessions, 4);
    assert_eq!(all_snap.summary.turns, 5);
    assert!(tiechui_snap.summary.tokens.total < all_snap.summary.tokens.total);

    let ext_claude_row = all_snap
        .recent_sessions
        .iter()
        .find(|s| s.external_cli && s.source == UsageRecordSource::Claude)
        .unwrap();
    assert_eq!(ext_claude_row.title, "Refactor deployment handbook");
    assert_eq!(ext_claude_row.turns, 1);
    assert_eq!(ext_claude_row.tokens.input, 1_000);
    assert_eq!(ext_claude_row.tokens.output, 800);
    assert_eq!(ext_claude_row.tokens.cache_read, 10_000);
    assert_eq!(ext_claude_row.tokens.cache_write, 4_000);
    approx_eq(ext_claude_row.cost_usd.unwrap(), 0.03525);

    let ext_codex_row = all_snap
        .recent_sessions
        .iter()
        .find(|s| s.external_cli && s.source == UsageRecordSource::Codex)
        .unwrap();
    assert_eq!(ext_codex_row.turns, 2);
    assert_eq!(ext_codex_row.tokens.input, 4_000 + 1_000);
    assert_eq!(ext_codex_row.tokens.cache_read, 6_000 + 4_000);
    assert_eq!(ext_codex_row.tokens.output, 1_500);
    assert_eq!(ext_codex_row.tokens.reasoning, 400);
    assert_eq!(ext_codex_row.tokens.total, 5_000 + 1_500 + 10_000);
    assert!(ext_codex_row.session_id.is_none());
    assert!(ext_codex_row.session_path.is_none());
}

#[test]
fn incremental_cache_hits_appends_deletes_version_mismatch_and_ttl() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    let project = tmp.path().join("cache-proj");
    let t = ts_days_ago(NOW_MS, 0);

    let file1 = write_raw_tiechui_session(
        &home,
        &project,
        "s1",
        None,
        t,
        &[usage_entry_raw(
            "e1",
            None,
            t,
            "anthropic",
            "anthropic/claude-sonnet-4-5",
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
    let file2 = write_raw_tiechui_session(
        &home,
        &project,
        "s2",
        None,
        t + 100,
        &[usage_entry_raw(
            "e2",
            None,
            t + 100,
            "openai",
            "openai/gpt-5.3-codex",
            None,
            Usage {
                input: 2_000,
                output: 300,
                cache_read: 0,
                cache_write: 0,
                ..Usage::default()
            },
        )],
    );

    let paths = UsageScanPaths::new(home.clone(), None, None);

    let (corpus1, stats1) = scan_all(&paths);
    assert_eq!(stats1.files_discovered, 2);
    assert_eq!(stats1.files_scanned, 2);
    assert_eq!(stats1.cache_hits, 0);
    assert_eq!(stats1.files_removed, 0);
    assert!(paths.cache_path.is_file());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(&paths.cache_path)
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);
    }

    let (corpus2, stats2) = scan_all(&paths);
    assert_eq!(stats2.files_discovered, 2);
    assert_eq!(stats2.files_scanned, 0);
    assert_eq!(stats2.cache_hits, 2);
    assert_eq!(corpus1.sessions.len(), corpus2.sessions.len());

    let appended = usage_entry_raw(
        "e1b",
        Some("e1"),
        t + 500,
        "anthropic",
        "anthropic/claude-sonnet-4-5",
        None,
        Usage {
            input: 500,
            output: 100,
            cache_read: 2_000,
            cache_write: 0,
            ..Usage::default()
        },
    );
    let mut text = fs::read_to_string(&file1).unwrap();
    text.push_str(&serde_json::to_string(&appended).unwrap());
    text.push('\n');
    fs::write(&file1, text).unwrap();

    let (corpus3, stats3) = scan_all(&paths);
    assert_eq!(stats3.files_discovered, 2);
    assert_eq!(stats3.files_scanned, 1);
    assert_eq!(stats3.cache_hits, 1);
    let snap3 = aggregate(&corpus3, UsageQueryParams::default(), NOW_MS, NOW_MS);
    assert_eq!(snap3.summary.turns, 3);
    assert_eq!(snap3.summary.tokens.input, 3_500);

    fs::remove_file(&file2).unwrap();
    let (corpus4, stats4) = scan_all(&paths);
    assert_eq!(stats4.files_discovered, 1);
    assert_eq!(stats4.files_scanned, 0);
    assert_eq!(stats4.cache_hits, 1);
    assert_eq!(stats4.files_removed, 1);
    let snap4 = aggregate(&corpus4, UsageQueryParams::default(), NOW_MS, NOW_MS);
    assert_eq!(snap4.summary.sessions, 1);
    assert_eq!(snap4.summary.turns, 2);

    let stale_cache = json!({
        "projection_version": USAGE_CACHE_PROJECTION_VERSION + 99,
        "files": {}
    });
    fs::write(&paths.cache_path, serde_json::to_vec(&stale_cache).unwrap()).unwrap();
    let (_corpus5, stats5) = scan_all(&paths);
    assert_eq!(stats5.files_discovered, 1);
    assert_eq!(stats5.files_scanned, 1);
    assert_eq!(stats5.cache_hits, 0);

    let service = UsageService::with_ttl(paths, Duration::from_secs(300));
    let s_a = service.snapshot_at(UsageQueryParams::default(), NOW_MS);
    assert_eq!(s_a.scanned_at, NOW_MS);
    let s_b = service.snapshot_at(UsageQueryParams::default(), NOW_MS + 60_000);
    assert_eq!(s_b.scanned_at, NOW_MS);
    let s_c = service.snapshot_at(UsageQueryParams::default(), NOW_MS + 300_000);
    assert_eq!(s_c.scanned_at, NOW_MS + 300_000);
    assert_eq!(service.last_scan_stats().unwrap().cache_hits, 1);
    let s_d = service.refresh_at(UsageQueryParams::default(), NOW_MS + 305_000);
    assert_eq!(s_d.scanned_at, NOW_MS + 305_000);
}

#[test]
fn heatmap_levels_peak_tiebreak_ranges_and_unpriced_cost_semantics() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    let project = tmp.path().join("metrics-proj");

    let samples = [
        (45u64, "local/qwen3-coder-next", 600u64),
        (20, "local/qwen3-coder-next", 250),
        (15, "local/qwen3-coder-next", 500),
        (10, "local/qwen3-coder-next", 750),
        (5, "local/qwen3-coder-next", 1_000),
        (2, "local/qwen3-coder-next", 1_000),
    ];

    for (idx, (days_ago, model, total_input)) in samples.iter().enumerate() {
        let ts = ts_days_ago(NOW_MS, *days_ago);
        write_raw_tiechui_session(
            &home,
            &project,
            &format!("unpriced-{idx}"),
            None,
            ts,
            &[usage_entry_raw(
                &format!("u-{idx}"),
                None,
                ts,
                "local",
                model,
                None,
                Usage {
                    input: *total_input,
                    output: 0,
                    cache_read: 0,
                    cache_write: 0,
                    ..Usage::default()
                },
            )],
        );
    }

    let paths = UsageScanPaths::new(home.clone(), None, None);
    let (corpus_unpriced, _) = scan_all(&paths);

    let snap_30d = aggregate(
        &corpus_unpriced,
        UsageQueryParams {
            source: UsageSource::All,
            scope: UsageScope::All,
            range: UsageRange::Days30,
        },
        NOW_MS,
        NOW_MS,
    );
    assert_eq!(snap_30d.summary.cost_usd, None);
    assert_eq!(snap_30d.summary.priced_models, 0);
    assert_eq!(
        snap_30d.summary.unpriced_models,
        vec!["qwen3-coder-next".to_owned()]
    );
    assert_eq!(snap_30d.daily.len(), 30);
    assert_eq!(snap_30d.heatmap.len(), 42);

    let date_of =
        |days_ago: u64| LocalDate::from_unix_ms(ts_days_ago(NOW_MS, days_ago)).to_string();
    let heat_day = |days_ago: u64| {
        let d = date_of(days_ago);
        snap_30d.heatmap.iter().find(|h| h.date == d).unwrap()
    };
    assert_eq!(heat_day(0).level, 0);
    assert!(!heat_day(0).is_peak);
    assert_eq!(heat_day(20).level, 1);
    assert_eq!(heat_day(15).level, 2);
    assert_eq!(heat_day(10).level, 3);
    assert_eq!(heat_day(5).level, 4);
    assert!(!heat_day(5).is_peak);
    assert_eq!(heat_day(2).level, 4);
    assert!(heat_day(2).is_peak);
    assert_eq!(snap_30d.heatmap.iter().filter(|h| h.is_peak).count(), 1);

    let snap_all = aggregate(
        &corpus_unpriced,
        UsageQueryParams {
            source: UsageSource::All,
            scope: UsageScope::All,
            range: UsageRange::All,
        },
        NOW_MS,
        NOW_MS,
    );
    assert_eq!(snap_all.daily.len(), 46);
    assert_eq!(snap_all.summary.turns, 6);

    let snap_7d = aggregate(
        &corpus_unpriced,
        UsageQueryParams {
            source: UsageSource::All,
            scope: UsageScope::All,
            range: UsageRange::Days7,
        },
        NOW_MS,
        NOW_MS,
    );
    assert_eq!(snap_7d.daily.len(), 7);
    assert_eq!(snap_7d.summary.turns, 2);
    assert_eq!(snap_7d.heatmap.len(), 42);
    assert_eq!(
        snap_7d
            .heatmap
            .iter()
            .find(|h| h.date == date_of(20))
            .unwrap()
            .level,
        1
    );

    let today_ts = ts_days_ago(NOW_MS, 0);
    write_raw_tiechui_session(
        &home,
        &project,
        "priced-today",
        None,
        today_ts,
        &[usage_entry_raw(
            "p-today",
            None,
            today_ts,
            "deepseek",
            "deepseek/deepseek-v3.2",
            None,
            Usage {
                input: 1_000_000,
                output: 0,
                cache_read: 0,
                cache_write: 0,
                ..Usage::default()
            },
        )],
    );
    let (corpus_mixed, _) = scan_all(&paths);
    let snap_mixed = aggregate(
        &corpus_mixed,
        UsageQueryParams {
            source: UsageSource::All,
            scope: UsageScope::All,
            range: UsageRange::Days7,
        },
        NOW_MS,
        NOW_MS,
    );
    approx_eq(snap_mixed.summary.cost_usd.unwrap(), 0.28);
    assert_eq!(snap_mixed.summary.priced_models, 1);
    assert_eq!(
        snap_mixed.summary.unpriced_models,
        vec!["qwen3-coder-next".to_owned()]
    );
    assert!(snap_mixed.by_project[0].has_unpriced);
}

#[test]
fn real_session_store_roundtrip_parses_cleanly() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    let project = tmp.path().join("real-store");
    fs::create_dir_all(&project).unwrap();
    let cancel = CancellationToken::new();

    let mut store =
        SessionStore::create_for_runtime(&home, &project, Some("claude"), false, None, &cancel)
            .unwrap();
    store
        .append(
            EntryKind::Custom {
                kind: "runtime.thread".into(),
                data: json!({ "id": "ext-real-1", "turn_end": true }),
            },
            &cancel,
        )
        .unwrap();
    let model = ModelRef {
        provider: "claude".into(),
        model: ModelId("claude-sonnet-4-6".into()),
    };
    store
        .append(
            EntryKind::Usage {
                usage: Usage {
                    partial: false,
                    input: 1_200,
                    output: 300,
                    cache_read: 8_800,
                    cache_write: 400,
                    reasoning: 50,
                    cache_write_1h: 0,
                    cost_nano_usd: None,
                },
                model: Some(model),
                request_id: None,
                prefix: None,
                tail_tokens: None,
            },
            &cancel,
        )
        .unwrap();
    drop(store);

    let paths = UsageScanPaths::new(home, None, None);
    let (corpus, stats) = scan_all(&paths);
    assert_eq!(stats.files_scanned, 1);
    assert_eq!(stats.parse_errors, 0);
    assert!(corpus.tiechui_runtime_threads.contains("ext-real-1"));

    let now = tiechui_session::now_ms();
    let snap = aggregate(
        &corpus,
        UsageQueryParams {
            source: UsageSource::Claude,
            scope: UsageScope::Tiechui,
            range: UsageRange::Days7,
        },
        now,
        now,
    );
    assert_eq!(snap.summary.sessions, 1);
    assert_eq!(snap.summary.turns, 1);
    assert_eq!(snap.summary.tokens.total, 1_200 + 300 + 8_800 + 400);
    assert_eq!(snap.summary.tokens.reasoning, 50);
    assert!(snap.summary.cost_usd.is_some());
}

#[test]
fn external_claude_cost_usd_and_forked_cross_file_dedup_and_codex_last_usage() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    let claude_dir = tmp.path().join("claude");
    let codex_dir = tmp.path().join("codex");
    let claude_proj = claude_dir.join("projects").join("repo-a");
    let codex_sess = codex_dir.join("sessions").join("2026");
    fs::create_dir_all(&claude_proj).unwrap();
    fs::create_dir_all(&codex_sess).unwrap();

    let shared_turn = json!({
        "type": "assistant",
        "sessionId": "claude-orig",
        "timestamp": "2026-12-03T11:00:00Z",
        "cwd": "/tmp/repo-a",
        "requestId": "req-shared",
        "costUSD": 0.123,
        "message": {
            "id": "msg-shared",
            "model": "claude-sonnet-4-5",
            "usage": {
                "input_tokens": 2_000,
                "output_tokens": 500,
                "cache_read_input_tokens": 8_000,
                "cache_creation_input_tokens": 0
            }
        }
    });
    fs::write(claude_proj.join("a-orig.jsonl"), format!("{shared_turn}\n")).unwrap();

    let forked_copy = json!({
        "type": "assistant",
        "sessionId": "claude-fork",
        "timestamp": "2026-12-03T11:00:00Z",
        "cwd": "/tmp/repo-a",
        "requestId": "req-shared",
        "costUSD": 0.123,
        "message": {
            "id": "msg-shared",
            "model": "claude-sonnet-4-5",
            "usage": {
                "input_tokens": 2_000,
                "output_tokens": 500,
                "cache_read_input_tokens": 8_000,
                "cache_creation_input_tokens": 0
            }
        }
    });
    let forked_new = json!({
        "type": "assistant",
        "sessionId": "claude-fork",
        "timestamp": "2026-12-03T11:05:00Z",
        "cwd": "/tmp/repo-a",
        "requestId": "req-new",
        "message": {
            "id": "msg-new",
            "model": "claude-sonnet-4-5",
            "usage": {
                "input_tokens": 1_000,
                "output_tokens": 200,
                "cache_read_input_tokens": 0,
                "cache_creation_input_tokens": 0
            }
        }
    });
    fs::write(
        claude_proj.join("b-fork.jsonl"),
        format!("{forked_copy}\n{forked_new}\n"),
    )
    .unwrap();

    let codex_lines = [
        json!({
            "timestamp": "2026-12-03T11:00:00Z",
            "type": "session_meta",
            "payload": { "id": "codex-last-1", "cwd": "/tmp/repo-b" }
        }),
        json!({
            "timestamp": "2026-12-03T11:00:00Z",
            "type": "turn_context",
            "payload": { "turn_id": "t1", "model": "o4-mini" }
        }),
        json!({
            "timestamp": "2026-12-03T11:01:00Z",
            "type": "event_msg",
            "payload": {
                "type": "token_count",
                "info": {
                    "total_token_usage": {
                        "input_tokens": 10_000,
                        "cached_input_tokens": 4_000,
                        "output_tokens": 1_000,
                        "reasoning_output_tokens": 250
                    },
                    "last_token_usage": {
                        "input_tokens": 10_000,
                        "cached_input_tokens": 4_000,
                        "output_tokens": 1_000,
                        "reasoning_output_tokens": 250
                    }
                }
            }
        }),
        json!({
            "timestamp": "2026-12-03T11:02:00Z",
            "type": "event_msg",
            "payload": {
                "type": "token_count",
                "info": {
                    "total_token_usage": {
                        "input_tokens": 9_900,
                        "cached_input_tokens": 4_000,
                        "output_tokens": 1_000,
                        "reasoning_output_tokens": 250
                    },
                    "last_token_usage": {
                        "input_tokens": 500,
                        "cached_input_tokens": 200,
                        "output_tokens": 100,
                        "reasoning_output_tokens": 0
                    }
                }
            }
        }),
    ];
    fs::write(
        codex_sess.join("rollout-last.jsonl"),
        codex_lines
            .iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\n")
            + "\n",
    )
    .unwrap();

    let paths = UsageScanPaths::new(home, Some(claude_dir), Some(codex_dir));
    let (corpus, _) = scan_all(&paths);

    let claude_snap = aggregate(
        &corpus,
        UsageQueryParams {
            source: UsageSource::Claude,
            scope: UsageScope::All,
            range: UsageRange::Days7,
        },
        NOW_MS,
        NOW_MS,
    );
    assert_eq!(claude_snap.summary.turns, 2);
    assert_eq!(claude_snap.summary.tokens.input, 3_000);
    assert_eq!(claude_snap.summary.tokens.output, 700);
    assert_eq!(claude_snap.summary.tokens.cache_read, 8_000);
    approx_eq(claude_snap.summary.cost_usd.unwrap(), 0.129);

    let codex_snap = aggregate(
        &corpus,
        UsageQueryParams {
            source: UsageSource::Codex,
            scope: UsageScope::All,
            range: UsageRange::Days7,
        },
        NOW_MS,
        NOW_MS,
    );
    assert_eq!(codex_snap.summary.turns, 1);
    assert_eq!(codex_snap.summary.tokens.input, 6_000);
    assert_eq!(codex_snap.summary.tokens.cache_read, 4_000);
    assert_eq!(codex_snap.summary.tokens.output, 1_000);
    assert_eq!(codex_snap.summary.tokens.reasoning, 250);
    assert_eq!(codex_snap.summary.tokens.total, 11_000);
}

#[test]
fn empty_corpus_and_corrupt_cache_recovery_and_limits() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    let paths = UsageScanPaths::new(home.clone(), None, None);

    fs::create_dir_all(paths.cache_path.parent().unwrap()).unwrap();
    fs::write(&paths.cache_path, b"{not-valid-json").unwrap();
    let (empty_corpus, empty_stats) = scan_all(&paths);
    assert_eq!(empty_stats.files_discovered, 0);
    assert_eq!(empty_stats.parse_errors, 0);

    let empty_all = aggregate(
        &empty_corpus,
        UsageQueryParams {
            source: UsageSource::All,
            scope: UsageScope::All,
            range: UsageRange::All,
        },
        NOW_MS,
        NOW_MS,
    );
    assert_eq!(empty_all.summary.sessions, 0);
    assert_eq!(empty_all.summary.turns, 0);
    assert_eq!(empty_all.summary.cache_reuse_rate, None);
    assert_eq!(empty_all.summary.overview_cache_ratio, None);
    assert_eq!(empty_all.summary.zero_cache_read_rate, None);
    assert_eq!(empty_all.summary.cost_usd, None);
    assert!(empty_all.daily.is_empty());
    assert_eq!(empty_all.heatmap.len(), 42);
    assert!(empty_all.heatmap.iter().all(|h| h.level == 0 && !h.is_peak));

    let project = tmp.path().join("many-sessions");
    let models = [
        "claude-sonnet-4-5",
        "claude-opus-4-6",
        "claude-haiku-4-5",
        "gpt-5.3-codex",
        "gpt-5-mini",
        "gemini-2.5-pro",
        "deepseek-v3.2",
        "glm-4.7",
    ];
    for i in 0..25u64 {
        let model = models[(i as usize) % models.len()];
        let ts = NOW_MS - (25 - i) * 60_000;
        write_raw_tiechui_session(
            &home,
            &project,
            &format!("many-{i:02}"),
            None,
            ts,
            &[usage_entry_raw(
                &format!("m-{i}"),
                None,
                ts,
                "p",
                model,
                None,
                Usage {
                    input: 1_000 + i * 100,
                    output: 200,
                    cache_read: 500,
                    cache_write: 0,
                    ..Usage::default()
                },
            )],
        );
    }

    let (corpus, stats) = scan_all(&paths);
    assert_eq!(stats.files_scanned, 25);
    let snap = aggregate(&corpus, UsageQueryParams::default(), NOW_MS, NOW_MS);
    assert_eq!(snap.summary.sessions, 25);
    assert_eq!(snap.by_model.len(), 8);
    assert_eq!(snap.top_models.len(), 6);
    assert_eq!(snap.recent_sessions.len(), 20);
    assert_eq!(
        snap.recent_sessions[0].session_id.as_deref(),
        Some("many-24")
    );
    assert_eq!(
        snap.recent_sessions[19].session_id.as_deref(),
        Some("many-05")
    );
}

#[test]
fn usage_cache_projection_version_matches_persisted_schema_layout() {
    assert_eq!(USAGE_CACHE_PROJECTION_VERSION, 1);

    let turn = ParsedUsageTurn {
        timestamp_ms: NOW_MS,
        model: "claude-sonnet-4-5".to_owned(),
        input: 100,
        output: 50,
        cache_read: 200,
        cache_write: 40,
        cache_write_1h: 10,
        reasoning: 5,
        cost_nano_usd: Some(1_000),
        dedupe_key: Some("k".to_owned()),
        cwd: Some("/tmp/proj".to_owned()),
    };
    let parsed = ParsedUsageFile {
        session_id: "s1".to_owned(),
        source: UsageRecordSource::Tiechui,
        parent_session_id: None,
        runtime_thread_ids: vec!["rt1".to_owned()],
        cwd: Some("/tmp/proj".to_owned()),
        first_message: Some("hello".to_owned()),
        turns: vec![turn],
    };
    let fingerprint = FileFingerprint {
        byte_len: 128,
        mtime_secs: 1_700_000_000,
        mtime_nanos: 42,
        dev: Some(1),
        ino: Some(2),
        canonical_path: None,
    };
    let entry = CachedFileEntry {
        kind: ScannedFileKind::TiechuiSession,
        fingerprint,
        parsed,
    };
    let mut files = std::collections::BTreeMap::new();
    files.insert("/tmp/s1.jsonl".to_owned(), entry);
    let cache = UsageCacheFile {
        projection_version: USAGE_CACHE_PROJECTION_VERSION,
        files,
    };

    let encoded = serde_json::to_vec(&cache).unwrap();
    let decoded: UsageCacheFile = serde_json::from_slice(&encoded).unwrap();

    let UsageCacheFile {
        projection_version,
        mut files,
    } = decoded;
    assert_eq!(projection_version, USAGE_CACHE_PROJECTION_VERSION);

    let CachedFileEntry {
        kind,
        fingerprint,
        parsed,
    } = files.remove("/tmp/s1.jsonl").unwrap();
    assert_eq!(kind, ScannedFileKind::TiechuiSession);

    let FileFingerprint {
        byte_len,
        mtime_secs,
        mtime_nanos,
        dev,
        ino,
        canonical_path,
    } = fingerprint;
    assert_eq!(
        (byte_len, mtime_secs, mtime_nanos, dev, ino, canonical_path),
        (128, 1_700_000_000, 42, Some(1), Some(2), None)
    );

    let ParsedUsageFile {
        session_id,
        source,
        parent_session_id,
        runtime_thread_ids,
        cwd,
        first_message,
        mut turns,
    } = parsed;
    assert_eq!(session_id, "s1");
    assert_eq!(source, UsageRecordSource::Tiechui);
    assert_eq!(parent_session_id, None);
    assert_eq!(runtime_thread_ids, vec!["rt1"]);
    assert_eq!(cwd.as_deref(), Some("/tmp/proj"));
    assert_eq!(first_message.as_deref(), Some("hello"));

    let ParsedUsageTurn {
        timestamp_ms,
        model,
        input,
        output,
        cache_read,
        cache_write,
        cache_write_1h,
        reasoning,
        cost_nano_usd,
        dedupe_key,
        cwd,
    } = turns.pop().unwrap();
    assert_eq!(
        (
            timestamp_ms,
            model.as_str(),
            input,
            output,
            cache_read,
            cache_write,
            cache_write_1h,
            reasoning,
            cost_nano_usd,
            dedupe_key.as_deref(),
            cwd.as_deref(),
        ),
        (
            NOW_MS,
            "claude-sonnet-4-5",
            100,
            50,
            200,
            40,
            10,
            5,
            Some(1_000),
            Some("k"),
            Some("/tmp/proj"),
        )
    );
}

#[test]
fn external_claude_subagent_merges_and_keeps_parent_title() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    let claude_dir = tmp.path().join("claude");
    let claude_proj = claude_dir.join("projects").join("repo-a");
    let sid = "claude-parent-1";
    let subagent_dir = claude_proj.join(sid).join("subagents");
    fs::create_dir_all(&subagent_dir).unwrap();

    let parent_lines = [
        json!({
            "type": "user",
            "sessionId": sid,
            "timestamp": "2026-12-03T11:00:00Z",
            "cwd": "/tmp/repo-a",
            "message": { "role": "user", "content": "Parent Claude session title" }
        }),
        json!({
            "type": "assistant",
            "sessionId": sid,
            "timestamp": "2026-12-03T11:01:00Z",
            "cwd": "/tmp/repo-a",
            "requestId": "req-parent",
            "message": {
                "id": "msg-parent",
                "model": "claude-sonnet-4-5",
                "usage": {
                    "input_tokens": 2_000,
                    "output_tokens": 400,
                    "cache_read_input_tokens": 5_000,
                    "cache_creation_input_tokens": 0
                }
            }
        }),
    ];
    fs::write(
        claude_proj.join(format!("{sid}.jsonl")),
        parent_lines
            .iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\n")
            + "\n",
    )
    .unwrap();

    let subagent_lines = [
        json!({
            "type": "user",
            "sessionId": sid,
            "timestamp": "2026-12-03T11:02:00Z",
            "cwd": "/tmp/repo-a",
            "message": { "role": "user", "content": "Subagent helper prompt" }
        }),
        json!({
            "type": "assistant",
            "sessionId": sid,
            "timestamp": "2026-12-03T11:03:00Z",
            "cwd": "/tmp/repo-a",
            "requestId": "req-sub",
            "message": {
                "id": "msg-sub",
                "model": "claude-haiku-4-5",
                "usage": {
                    "input_tokens": 600,
                    "output_tokens": 150,
                    "cache_read_input_tokens": 1_000,
                    "cache_creation_input_tokens": 0
                }
            }
        }),
    ];
    fs::write(
        subagent_dir.join("agent-1.jsonl"),
        subagent_lines
            .iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\n")
            + "\n",
    )
    .unwrap();

    let paths = UsageScanPaths::new(home, Some(claude_dir), None);
    let (corpus, _) = scan_all(&paths);
    let snap = aggregate(
        &corpus,
        UsageQueryParams {
            source: UsageSource::Claude,
            scope: UsageScope::All,
            range: UsageRange::Days7,
        },
        NOW_MS,
        NOW_MS,
    );

    assert_eq!(snap.summary.sessions, 1);
    assert_eq!(snap.summary.turns, 2);
    assert_eq!(snap.summary.tokens.input, 2_600);
    assert_eq!(snap.summary.tokens.output, 550);
    assert_eq!(snap.summary.tokens.cache_read, 6_000);
    assert_eq!(snap.recent_sessions.len(), 1);
    assert_eq!(snap.recent_sessions[0].turns, 2);
    assert_eq!(snap.recent_sessions[0].title, "Parent Claude session title");

    let tmp_ordered = tempfile::tempdir().unwrap();
    let home_ordered = tmp_ordered.path().join("home");
    let claude_dir_ordered = tmp_ordered.path().join("claude");
    let sid_ordered = "claude-parent-ordered";
    let subagent_first_dir = claude_dir_ordered
        .join("projects")
        .join("repo-a")
        .join(sid_ordered)
        .join("subagents");
    let transcripts_dir = claude_dir_ordered.join("transcripts");
    fs::create_dir_all(&subagent_first_dir).unwrap();
    fs::create_dir_all(&transcripts_dir).unwrap();

    let ordered_subagent_lines = [
        json!({
            "type": "user",
            "sessionId": sid_ordered,
            "timestamp": "2026-12-03T11:02:00Z",
            "cwd": "/tmp/repo-a",
            "message": { "role": "user", "content": "Subagent helper prompt" }
        }),
        json!({
            "type": "assistant",
            "sessionId": sid_ordered,
            "timestamp": "2026-12-03T11:03:00Z",
            "cwd": "/tmp/repo-a",
            "requestId": "req-sub-ordered",
            "message": {
                "id": "msg-sub-ordered",
                "model": "claude-haiku-4-5",
                "usage": {
                    "input_tokens": 500,
                    "output_tokens": 100,
                    "cache_read_input_tokens": 0,
                    "cache_creation_input_tokens": 0
                }
            }
        }),
    ];
    fs::write(
        subagent_first_dir.join("agent-1.jsonl"),
        ordered_subagent_lines
            .iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\n")
            + "\n",
    )
    .unwrap();

    let ordered_parent_lines = [
        json!({
            "type": "user",
            "sessionId": sid_ordered,
            "timestamp": "2026-12-03T11:00:00Z",
            "cwd": "/tmp/repo-a",
            "message": { "role": "user", "content": "Parent Claude session title" }
        }),
        json!({
            "type": "assistant",
            "sessionId": sid_ordered,
            "timestamp": "2026-12-03T11:01:00Z",
            "cwd": "/tmp/repo-a",
            "requestId": "req-parent-ordered",
            "message": {
                "id": "msg-parent-ordered",
                "model": "claude-sonnet-4-5",
                "usage": {
                    "input_tokens": 1_000,
                    "output_tokens": 200,
                    "cache_read_input_tokens": 0,
                    "cache_creation_input_tokens": 0
                }
            }
        }),
    ];
    fs::write(
        transcripts_dir.join(format!("{sid_ordered}.jsonl")),
        ordered_parent_lines
            .iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\n")
            + "\n",
    )
    .unwrap();

    let paths_ordered = UsageScanPaths::new(home_ordered, Some(claude_dir_ordered), None);
    let (corpus_ordered, _) = scan_all(&paths_ordered);
    let snap_ordered = aggregate(
        &corpus_ordered,
        UsageQueryParams {
            source: UsageSource::Claude,
            scope: UsageScope::All,
            range: UsageRange::Days7,
        },
        NOW_MS,
        NOW_MS,
    );

    assert_eq!(snap_ordered.summary.sessions, 1);
    assert_eq!(snap_ordered.summary.turns, 2);
    assert_eq!(snap_ordered.recent_sessions.len(), 1);
    assert_eq!(
        snap_ordered.recent_sessions[0].title,
        "Parent Claude session title"
    );
}
