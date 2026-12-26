use std::collections::HashSet;
use std::path::{Path, PathBuf};

use tiechui_core::queue::InputQueue;
use tiechui_session::{SessionStore, Summary};
use tokio_util::sync::CancellationToken;

const DAY_MS: u64 = 24 * 60 * 60 * 1000;

fn is_held_cheaply(
    summary: &Summary,
    home: &Path,
    open: &HashSet<PathBuf>,
    pending_ids: &HashSet<String>,
    before: u64,
) -> bool {
    summary.meta.archived_at.is_some()
        || summary.modified >= before
        || open.contains(&summary.path)
        || pending_ids.contains(&summary.header.id)
        || summary.meta.pinned
        || summary.meta.unread
        || summary.meta.restored_at.is_some_and(|at| at >= before)
        || !super::is_non_bot_session_cwd(home, &summary.header.cwd)
}

fn is_held_by_store(path: &Path, cancel: &CancellationToken) -> Result<bool, String> {
    if cancel.is_cancelled() {
        return Err("operation cancelled".into());
    }
    let Ok(store) = SessionStore::open_read_only(path, cancel) else {
        if cancel.is_cancelled() {
            return Err("operation cancelled".into());
        }
        return Ok(true);
    };
    let Ok(queue) = InputQueue::restore(&store) else {
        return Ok(true);
    };
    Ok(!queue.is_empty())
}

/// Archives inactive sessions eligible for auto-archiving and returns their paths.
pub(super) fn archive_before(
    home: &Path,
    open: &[PathBuf],
    pending_ids: &HashSet<String>,
    cancel: &CancellationToken,
) -> Result<Vec<PathBuf>, String> {
    let config = crate::setup::user_config(&home.join("config.toml"))?;
    let Some(days) = config.sessions.archive_after_days else {
        return Ok(vec![]);
    };
    let now = tiechui_session::now_ms();
    let before = now.saturating_sub(days.saturating_mul(DAY_MS));
    let open: HashSet<PathBuf> = open
        .iter()
        .map(|path| super::canonical_session_path(path))
        .collect();
    let (summaries, _) =
        tiechui_session::summaries_without_text(home, None, cancel).map_err(|e| e.to_string())?;
    let mut archived = vec![];
    for summary in summaries {
        if is_held_cheaply(&summary, home, &open, pending_ids, before)
            || is_held_by_store(&summary.path, cancel)?
        {
            continue;
        }
        tiechui_session::update_meta(&summary.path, |meta| {
            meta.archived_at = Some(now);
            meta.restored_at = None;
        })
        .map_err(|e| e.to_string())?;
        archived.push(summary.path);
    }
    Ok(archived)
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeSet, HashSet};
    use std::fs;
    use std::path::{Path, PathBuf};

    use serde_json::{Value, json};
    use tiechui_core::queue::{InputBatch, InputQueue, queued_input, user_entry};
    #[cfg(feature = "fake-runtime")]
    use tiechui_protocol::EventKind;
    #[cfg(feature = "fake-runtime")]
    use tiechui_protocol::app::{LiveState, Snapshot};
    use tiechui_protocol::app::{SessionMarks, SessionSummary};
    use tiechui_protocol::{
        InputContent, InputDelivery, QueueTarget, RuntimeOptions, SubmissionId,
    };
    use tiechui_session::{SessionStore, meta, update_meta};
    use tokio_util::sync::CancellationToken;

    use super::{DAY_MS, archive_before};
    use crate::app_server::tests::TestClient;
    use crate::app_server::{Server, canonical_session_path};

    const OLD_TS: u64 = 1_000;

    fn write_archive_config(home: &Path, days: u64) {
        fs::create_dir_all(home).unwrap();
        fs::write(
            home.join("config.toml"),
            format!("[sessions]\narchive_after_days = {days}\n"),
        )
        .unwrap();
    }

    fn user_message_line(id: &str, parent_id: Option<&str>, timestamp: u64, text: &str) -> Value {
        json!({
            "id": id,
            "parent_id": parent_id,
            "timestamp": timestamp,
            "kind": "message",
            "model": null,
            "message": { "role": "user", "content": [{ "kind": "text", "text": text }] }
        })
    }

    fn create_session_lines(
        home: &Path,
        cwd: &Path,
        runtime: Option<&str>,
        lines: &[Value],
    ) -> PathBuf {
        let cancel = CancellationToken::new();
        let path = SessionStore::create_for_runtime(home, cwd, runtime, false, None, &cancel)
            .unwrap()
            .path()
            .to_owned();
        let mut text = fs::read_to_string(&path).unwrap();
        for line in lines {
            text.push_str(&line.to_string());
            text.push('\n');
        }
        fs::write(&path, text).unwrap();
        path
    }

    fn create_old_session(home: &Path, cwd: &Path, extra_lines: &[Value]) -> PathBuf {
        let mut lines = vec![user_message_line("m-old", None, OLD_TS, "hello")];
        lines.extend_from_slice(extra_lines);
        create_session_lines(home, cwd, None, &lines)
    }

    fn create_queued_session(home: &Path, cwd: &Path, deliver: bool) -> PathBuf {
        let cancel = CancellationToken::new();
        let mut store = SessionStore::create(home, cwd, &cancel).unwrap();
        let mut queue = InputQueue::restore(&store).unwrap();
        let input = queued_input(
            SubmissionId("sub-1".into()),
            vec![InputContent::Text {
                text: "queued follow-up".into(),
            }],
            None,
            QueueTarget {
                runtime: tiechui_protocol::DEFAULT_RUNTIME.into(),
                provider: "mock".into(),
                model: "alpha".into(),
                runtime_options: RuntimeOptions::default(),
                thinking: None,
            },
        );
        let push_entry = queue.push(input.clone(), InputDelivery::FollowUp);
        store.append(push_entry, &cancel).unwrap();
        if deliver {
            let batch = InputBatch::from(input);
            store
                .append(user_entry(&batch, InputDelivery::FollowUp, None), &cancel)
                .unwrap();
        }
        let path = store.path().to_owned();
        drop(store);
        backdate_session_timestamps(&path, OLD_TS, false);
        if !deliver {
            let mut text = fs::read_to_string(&path).unwrap();
            let last_id = last_entry_id(&text);
            text.push_str(&user_message_line("m-base", Some(&last_id), OLD_TS, "seed").to_string());
            text.push('\n');
            fs::write(&path, text).unwrap();
        }
        path
    }

    fn last_entry_id(text: &str) -> String {
        let last = text.lines().last().unwrap();
        let parsed: Value = serde_json::from_str(last).unwrap();
        parsed["id"].as_str().unwrap().to_owned()
    }

    fn backdate_session_timestamps(path: &Path, timestamp: u64, keep_len: bool) {
        let raw = fs::read_to_string(path).unwrap();
        let mut out = String::with_capacity(raw.len());
        for (idx, line) in raw.lines().enumerate() {
            if idx == 0 {
                out.push_str(line);
                out.push('\n');
                continue;
            }
            let mut value: Value = serde_json::from_str(line).unwrap();
            if value.get("timestamp").is_some() {
                value["timestamp"] = json!(timestamp);
            }
            let mut rewritten = value.to_string();
            if keep_len {
                let pad = line.len().checked_sub(rewritten.len()).unwrap();
                rewritten.extend(std::iter::repeat_n(' ', pad));
            }
            out.push_str(&rewritten);
            out.push('\n');
        }
        if keep_len {
            assert_eq!(out.len(), raw.len());
        }
        fs::write(path, out).unwrap();
    }

    fn create_old_with_meta(
        home: &Path,
        cwd: &Path,
        change: impl FnOnce(&mut tiechui_session::Meta),
    ) -> PathBuf {
        let path = create_old_session(home, cwd, &[]);
        update_meta(&path, change).unwrap();
        path
    }

    fn verify_hold_outcomes(
        outcomes: &[(&str, PathBuf, bool)],
        archived: &[PathBuf],
        already_archived: &Path,
        restored_expired: &Path,
    ) {
        let actual: BTreeSet<PathBuf> = archived.iter().cloned().collect();
        let expected: BTreeSet<PathBuf> = outcomes
            .iter()
            .filter(|(_, _, expect_archived)| *expect_archived)
            .map(|(_, path, _)| canonical_session_path(path))
            .collect();
        assert_eq!(actual, expected);

        for (label, path, expect_archived) in outcomes {
            let loaded = meta(path).unwrap();
            if path == already_archived {
                assert_eq!(loaded.archived_at, Some(500), "{label}");
            } else {
                assert_eq!(loaded.archived_at.is_some(), *expect_archived, "{label}");
            }
        }
        assert_eq!(meta(restored_expired).unwrap().restored_at, None);
    }

    #[test]
    fn auto_archive_keeps_held_sessions_and_archives_eligible_ones() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let work = dir.path().join("work");
        fs::create_dir_all(&work).unwrap();
        write_archive_config(&home, 30);

        let now = tiechui_session::now_ms();
        let open_path = create_old_session(&home, &work, &[]);
        let already_archived = create_old_with_meta(&home, &work, |m| m.archived_at = Some(500));
        let restored_expired = create_old_with_meta(&home, &work, |m| m.restored_at = Some(OLD_TS));
        let unreadable_scan = create_old_session(&home, &work, &[]);
        fs::write(
            &unreadable_scan,
            format!(
                "{}{{broken-json\n",
                fs::read_to_string(&unreadable_scan).unwrap()
            ),
        )
        .unwrap();

        let unreadable_store = create_old_session(
            &home,
            &work,
            &[json!({
                "id": "bad-model",
                "parent_id": "m-old",
                "timestamp": OLD_TS + 1,
                "kind": "model_change"
            })],
        );
        let unreadable_queue = create_old_session(
            &home,
            &work,
            &[json!({
                "id": "bad-queue",
                "parent_id": "m-old",
                "timestamp": OLD_TS + 1,
                "kind": "custom",
                "custom_kind": "queue.update",
                "data": { "broken": true }
            })],
        );

        let mut outcomes = vec![
            ("plain_old", create_old_session(&home, &work, &[]), true),
            (
                "recent",
                create_session_lines(
                    &home,
                    &work,
                    None,
                    &[user_message_line("m1", None, now, "new")],
                ),
                false,
            ),
            ("already_archived", already_archived.clone(), false),
            ("open", open_path.clone(), false),
            (
                "pinned",
                create_old_with_meta(&home, &work, |m| m.pinned = true),
                false,
            ),
            (
                "unread",
                create_old_with_meta(&home, &work, |m| m.unread = true),
                false,
            ),
            (
                "queued_pending",
                create_queued_session(&home, &work, false),
                false,
            ),
            (
                "queued_delivered",
                create_queued_session(&home, &work, true),
                true,
            ),
            (
                "restored_recent",
                create_old_with_meta(&home, &work, |m| m.restored_at = Some(now - DAY_MS)),
                false,
            ),
            ("restored_expired", restored_expired.clone(), true),
            ("unreadable_scan", unreadable_scan, false),
            ("unreadable_store", unreadable_store.clone(), false),
            ("unreadable_queue", unreadable_queue.clone(), false),
            (
                "interrupted_last_turn",
                create_old_session(
                    &home,
                    &work,
                    &[json!({
                        "id": "m-cancelled",
                        "parent_id": "m-old",
                        "timestamp": OLD_TS + 1,
                        "kind": "message",
                        "model": { "provider": "mock", "model": "alpha" },
                        "stop_reason": "cancelled",
                        "message": { "role": "assistant", "content": [{ "kind": "text", "text": "partial" }] }
                    })],
                ),
                true,
            ),
        ];
        #[cfg(feature = "workspace")]
        {
            let bot_dir = home.join("bots/helper");
            fs::create_dir_all(&bot_dir).unwrap();
            outcomes.push(("bot_dir", create_old_session(&home, &bot_dir, &[]), false));
        }

        let cancel = CancellationToken::new();
        assert!(SessionStore::open_read_only(&unreadable_store, &cancel).is_err());
        let bad_queue_store = SessionStore::open_read_only(&unreadable_queue, &cancel).unwrap();
        assert!(InputQueue::restore(&bad_queue_store).is_err());

        let archived = archive_before(&home, &[open_path], &HashSet::new(), &cancel).unwrap();
        verify_hold_outcomes(&outcomes, &archived, &already_archived, &restored_expired);
    }

    #[cfg(feature = "workspace")]
    #[test]
    fn auto_archive_treats_bot_dispatched_worktree_as_ordinary_session() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let repo = dir.path().join("repo");
        let bot_dir = home.join("bots/helper");
        fs::create_dir_all(&repo).unwrap();
        fs::create_dir_all(&bot_dir).unwrap();
        write_archive_config(&home, 30);

        fs::write(repo.join("README.md"), "hi\n").unwrap();
        for args in [
            &["init", "-q"][..],
            &["config", "user.name", "Tiechui"][..],
            &["config", "user.email", "tiechui@example.com"][..],
            &["config", "commit.gpgsign", "false"][..],
            &["add", "."][..],
            &["commit", "-q", "-m", "init"][..],
        ] {
            let out = std::process::Command::new("git")
                .current_dir(&repo)
                .args(args)
                .output()
                .unwrap();
            assert!(out.status.success(), "git {args:?}: {out:?}");
        }

        let wt = tiechui_workspace::create_bot_worktree_with_options(
            &home,
            &repo,
            tiechui_workspace::CreateWorktreeOptions::default(),
            "bot-1",
            &tiechui_protocol::ThreadId("coord-1".into()),
            &std::collections::BTreeMap::new(),
        )
        .unwrap();
        let wt_old = create_old_session(&home, Path::new(&wt.path), &[]);
        let bot_old = create_old_session(&home, &bot_dir, &[]);

        let cancel = CancellationToken::new();
        let archived = archive_before(&home, &[], &HashSet::new(), &cancel).unwrap();
        assert_eq!(archived, vec![canonical_session_path(&wt_old)]);
        assert!(meta(&wt_old).unwrap().archived_at.is_some());
        assert_eq!(meta(&bot_old).unwrap().archived_at, None);
    }

    #[cfg(feature = "fake-runtime")]
    #[tokio::test]
    async fn auto_archive_live_server_keeps_session_waiting_for_approval() {
        let Some(home) = crate::app_server::tests::isolated_home_child_with(
            "TC_AUTO_ARCHIVE_APPROVAL",
            "app_server::auto_archive::tests::auto_archive_live_server_keeps_session_waiting_for_approval",
            |cmd, home| {
                let script = home.parent().unwrap().join("fake-approval-script.json");
                fs::write(
                    &script,
                    json!({
                        "turns": [{
                            "steps": [{
                                "op": "approval",
                                "tool": "bash",
                                "values": ["echo approve-me"]
                            }]
                        }]
                    })
                    .to_string(),
                )
                .unwrap();
                cmd.env(tiechui_runtime::fake::SCRIPT_ENV, &script);
            },
        ) else {
            return;
        };

        let work = home.parent().unwrap().join("work");
        fs::create_dir_all(&work).unwrap();
        let waiting_old = create_session_lines(
            &home,
            &work,
            Some("fake"),
            &[user_message_line("m-old", None, OLD_TS, "earlier")],
        );
        let plain_old = create_old_session(&home, &work, &[]);

        let server = Server::new(home.clone());
        let archiving = tokio::spawn(server.clone().archive_inactive());
        let mut client = TestClient::new(server.clone());

        let snap: Snapshot = client
            .call_ok("session/open", json!({ "path": waiting_old }))
            .await;
        let _: Value = client
            .call_ok(
                "session/submit",
                json!({
                    "thread_id": snap.thread_id,
                    "op": {
                        "kind": "user_input",
                        "delivery": "steer",
                        "content": [{ "kind": "text", "text": "trigger approval" }]
                    }
                }),
            )
            .await;
        client
            .wait_matching("approval_requested", |msg| {
                if msg.get("method") != Some(&json!("session/event")) {
                    return None;
                }
                let ev: tiechui_protocol::app::SessionEvent =
                    serde_json::from_value(msg["params"].clone()).ok()?;
                matches!(ev.event.event, EventKind::ApprovalRequested { .. }).then_some(())
            })
            .await;

        backdate_session_timestamps(&waiting_old, OLD_TS, true);
        let _: Value = client
            .call_ok(
                "session/close",
                json!({ "thread_id": snap.thread_id, "keep_running": true }),
            )
            .await;

        let listed: Vec<SessionSummary> =
            client.call_ok("session/list", json!({ "cwd": work })).await;
        let waiting_summary = listed
            .iter()
            .find(|s| s.thread_id == snap.thread_id)
            .unwrap();
        assert_eq!(waiting_summary.live, Some(LiveState::Waiting));
        assert_eq!(waiting_summary.modified, OLD_TS);

        let _: Value = client
            .call_ok(
                "config/update",
                json!({ "key": "sessions.archive_after_days", "value": 30 }),
            )
            .await;
        let archived_notice = client
            .wait_matching("session/archived", |msg| {
                (msg.get("method") == Some(&json!("session/archived")))
                    .then(|| msg["params"].clone())
            })
            .await;
        assert_eq!(
            archived_notice,
            json!({
                "path": canonical_session_path(&plain_old).display().to_string(),
                "archived": true
            })
        );
        assert!(meta(&plain_old).unwrap().archived_at.is_some());
        assert_eq!(meta(&waiting_old).unwrap().archived_at, None);

        archiving.abort();
        client.close().await;
    }

    async fn assert_mark_and_no_sessions_changed(
        client: &mut TestClient,
        cwd: &Path,
        path: &Path,
        params: Value,
        expected: SessionMarks,
    ) {
        client.drain_notices();
        let reply: Value = client.call_ok("session/mark", params).await;
        assert_eq!(reply, Value::Null);
        let raw_list: Value = client.call_ok("session/list", json!({ "cwd": cwd })).await;
        assert!(!client.buffered_has_method("sessions/changed"));
        let item = raw_list
            .as_array()
            .unwrap()
            .iter()
            .find(|v| v["path"] == json!(canonical_session_path(path).display().to_string()))
            .unwrap();
        assert_eq!(
            item["marks"],
            json!({ "pinned": expected.pinned, "unread": expected.unread })
        );
        let parsed: SessionSummary = serde_json::from_value(item.clone()).unwrap();
        assert_eq!(parsed.marks, Some(expected));
    }

    #[tokio::test]
    async fn auto_archive_rpc_mark_archive_restore_and_list_marks() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let work = dir.path().join("work");
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(&work).unwrap();
        let path = create_old_session(&home, &work, &[]);

        let server = Server::new(home.clone());
        let mut client = TestClient::new(server.clone());

        let raw_initial: Value = client.call_ok("session/list", json!({ "cwd": work })).await;
        assert_eq!(
            raw_initial[0]["marks"],
            json!({ "pinned": false, "unread": false })
        );
        let mut legacy_json = raw_initial[0].clone();
        legacy_json.as_object_mut().unwrap().remove("marks");
        let legacy: SessionSummary = serde_json::from_value(legacy_json).unwrap();
        assert_eq!(legacy.marks, None);

        for (params, expected) in [
            (
                json!({ "path": path, "pinned": true }),
                SessionMarks {
                    pinned: true,
                    unread: false,
                },
            ),
            (
                json!({ "path": path, "unread": true }),
                SessionMarks {
                    pinned: true,
                    unread: true,
                },
            ),
            (
                json!({ "path": path, "pinned": false }),
                SessionMarks {
                    pinned: false,
                    unread: true,
                },
            ),
            (
                json!({ "path": path, "unread": false }),
                SessionMarks::default(),
            ),
        ] {
            assert_mark_and_no_sessions_changed(&mut client, &work, &path, params, expected).await;
        }
        assert!(!path.with_extension("meta.json").exists());

        let _: Value = client
            .call_ok(
                "session/archive",
                json!({ "path": path, "archived": false }),
            )
            .await;
        assert_eq!(meta(&path).unwrap().restored_at, None);

        let _: Value = client
            .call_ok("session/archive", json!({ "path": path, "archived": true }))
            .await;
        let archived_meta = meta(&path).unwrap();
        assert!(archived_meta.archived_at.is_some());
        assert_eq!(archived_meta.restored_at, None);

        let _: Value = client
            .call_ok(
                "session/archive",
                json!({ "path": path, "archived": false }),
            )
            .await;
        let restored = meta(&path).unwrap();
        assert_eq!(restored.archived_at, None);
        let first_restored_at = restored.restored_at.expect("restored_at recorded");

        let _: Value = client
            .call_ok(
                "session/archive",
                json!({ "path": path, "archived": false }),
            )
            .await;
        assert_eq!(meta(&path).unwrap().restored_at, Some(first_restored_at));

        let _: Value = client
            .call_ok("session/archive", json!({ "path": path, "archived": true }))
            .await;
        let rearchived = meta(&path).unwrap();
        assert!(rearchived.archived_at.is_some());
        assert_eq!(rearchived.restored_at, None);

        client.close().await;
    }

    #[cfg(feature = "workspace")]
    #[tokio::test]
    async fn auto_archive_bot_sessions_list_includes_marks() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        fs::create_dir_all(&home).unwrap();
        let server = Server::new(home.clone());
        let mut client = TestClient::new(server.clone());
        let bot: tiechui_protocol::app::BotRecord = client
            .call_ok("bots/create", json!({ "name": "Helper" }))
            .await;
        let path = create_old_session(&home, &bot.path, &[]);
        assert_mark_and_no_sessions_changed(
            &mut client,
            &bot.path,
            &path,
            json!({ "path": path, "pinned": true }),
            SessionMarks {
                pinned: true,
                unread: false,
            },
        )
        .await;
        client.close().await;
    }
}
