#![allow(clippy::unwrap_used)]

use std::fs;
use std::path::Path;

use tiechui_protocol::ThreadId;
use tiechui_protocol::app::BotCreateParams;
use tiechui_protocol::bot_items::{
    BOT_ITEM_COMMENT_FILES_MAX_COUNT, BOT_ITEM_DESCRIPTION_MAX_CHARS, BOT_ITEM_TITLE_MAX_CHARS,
    BOT_ITEM_WAIT_NOTE_MAX_CHARS, BotItemActor, BotItemAnswerEntry, BotItemCancelBatchParams,
    BotItemCancelEntry, BotItemCommentParams, BotItemCreateParams, BotItemEventKind,
    BotItemGetParams, BotItemLinkKind, BotItemLinkParams, BotItemQuestionInput,
    BotItemQuestionItem, BotItemQuestionOption, BotItemSnoozeParams, BotItemSource, BotItemStatus,
    BotItemUpdateParams,
};
use tiechui_workspace::{
    BotErrorKind, BotItemsStore, BotRegistry, is_silent_bot_reply, render_bot_items_guidelines,
};

fn create_test_bot(home: &Path) -> String {
    let registry = BotRegistry::new(home.to_path_buf());
    registry
        .create(
            &BotCreateParams {
                name: "Ops Assistant".into(),
                description: Some("跟进发布与巡检事项".into()),
                ..Default::default()
            },
            Path::new("/usr/local/bin/chui"),
        )
        .unwrap()
        .id
}

#[test]
fn five_state_storage_permissions_limits_and_anti_reopen_guard() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("home");
    let bot_id = create_test_bot(&home);
    let store = BotItemsStore::new(home.clone());

    assert!(store.list(&bot_id).unwrap().is_empty());
    let items_json = home.join("bots/ops-assistant/items.json");
    assert!(!items_json.exists());

    let overlong_title = "字".repeat(BOT_ITEM_TITLE_MAX_CHARS + 1);
    let err = store
        .create_at(
            &BotItemCreateParams {
                bot_id: bot_id.clone(),
                title: overlong_title,
                description: None,
                done_means: None,
                status: None,
                wait_note: None,
                chat_session_id: None,
                source: None,
                question: None,
                close_note: None,
            },
            BotItemActor::Owner,
            1_000,
        )
        .unwrap_err();
    assert_eq!(err.kind, BotErrorKind::InvalidInput);

    let overlong_desc = "x".repeat(BOT_ITEM_DESCRIPTION_MAX_CHARS + 1);
    assert!(
        store
            .create_at(
                &BotItemCreateParams {
                    bot_id: bot_id.clone(),
                    title: "合法标题".into(),
                    description: Some(overlong_desc),
                    done_means: None,
                    status: None,
                    wait_note: None,
                    chat_session_id: None,
                    source: None,
                    question: None,
                    close_note: None,
                },
                BotItemActor::Owner,
                1_000,
            )
            .is_err()
    );

    let d1 = store
        .create_at(
            &BotItemCreateParams {
                bot_id: bot_id.clone(),
                title: "升级备份脚本".into(),
                description: Some("梳理增量冷备逻辑".into()),
                done_means: Some("演练恢复耗时 < 5 分钟".into()),
                status: None,
                wait_note: None,
                chat_session_id: Some(ThreadId("sess-main".into())),
                source: Some(BotItemSource::Schedule),
                question: None,
                close_note: None,
            },
            BotItemActor::Bot {
                session_id: Some(ThreadId("sess-main".into())),
            },
            1_000,
        )
        .unwrap();
    assert_eq!(d1.item.number, 1);
    assert_eq!(d1.item.status, BotItemStatus::Planned);
    assert_eq!(d1.item.source, BotItemSource::Schedule);

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(&items_json).unwrap().permissions().mode() & 0o7777;
        assert_eq!(mode, 0o600);
    }

    let bound = store
        .bind_subagent_at(
            &bot_id,
            1,
            "sess-main/ag1",
            Some("worker-backup"),
            BotItemActor::Bot {
                session_id: Some(ThreadId("sess-main".into())),
            },
            2_000,
        )
        .unwrap();
    assert_eq!(bound.item.status, BotItemStatus::Working);
    assert_eq!(bound.item.links.len(), 1);
    assert_eq!(bound.item.links[0].kind, BotItemLinkKind::Session);
    assert_eq!(bound.item.links[0].target, "sess-main/ag1");

    let missing_reason = store
        .update_at(
            &BotItemUpdateParams {
                bot_id: bot_id.clone(),
                item_id: "#1".into(),
                status: Some(BotItemStatus::Canceled),
                ..Default::default()
            },
            BotItemActor::Owner,
            3_000,
        )
        .unwrap_err();
    assert_eq!(missing_reason.kind, BotErrorKind::InvalidInput);

    let canceled = store
        .update_at(
            &BotItemUpdateParams {
                bot_id: bot_id.clone(),
                item_id: "1".into(),
                status: Some(BotItemStatus::Canceled),
                close_note: Some(Some("本季度暂缓冷备改造".into())),
                ..Default::default()
            },
            BotItemActor::Owner,
            3_500,
        )
        .unwrap();
    assert_eq!(canceled.item.status, BotItemStatus::Canceled);
    assert!(canceled.item.canceled_by_owner);
    assert_eq!(
        canceled.item.close_note.as_deref(),
        Some("本季度暂缓冷备改造")
    );

    for reopen_status in [
        BotItemStatus::Planned,
        BotItemStatus::Working,
        BotItemStatus::Waiting,
        BotItemStatus::NeedsYou,
    ] {
        let blocked = store
            .update_at(
                &BotItemUpdateParams {
                    bot_id: bot_id.clone(),
                    item_id: d1.item.id.clone(),
                    status: Some(reopen_status),
                    ..Default::default()
                },
                BotItemActor::Bot {
                    session_id: Some(ThreadId("sess-main".into())),
                },
                4_000,
            )
            .unwrap_err();
        assert_eq!(blocked.kind, BotErrorKind::InvalidInput);
        assert!(blocked.message.contains("comment"), "{}", blocked.message);
    }

    let bot_comment = store
        .comment_at(
            &BotItemCommentParams {
                bot_id: bot_id.clone(),
                item_id: "#1".into(),
                text: "线上发现旧脚本报错，建议重新开启此事项".into(),
                plain: true,
                question_event_id: None,
                answers: vec![],
                files: vec![],
            },
            BotItemActor::Bot {
                session_id: Some(ThreadId("sess-main".into())),
            },
            4_500,
        )
        .unwrap();
    assert_eq!(bot_comment.item.status, BotItemStatus::Canceled);

    let owner_reopened = store
        .update_at(
            &BotItemUpdateParams {
                bot_id: bot_id.clone(),
                item_id: "#1".into(),
                status: Some(BotItemStatus::Working),
                ..Default::default()
            },
            BotItemActor::Owner,
            5_000,
        )
        .unwrap();
    assert_eq!(owner_reopened.item.status, BotItemStatus::Working);
    assert!(!owner_reopened.item.canceled_by_owner);
    assert_eq!(owner_reopened.item.close_note, None);
}

#[test]
fn structured_questions_plain_comments_version_conflicts_snooze_and_batch_cancel() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("home");
    let bot_id = create_test_bot(&home);
    let store = BotItemsStore::new(home.clone());

    let q1 = BotItemQuestionInput {
        context: Some("数据库迁移脚本已就绪，请确认执行策略。".into()),
        questions: vec![
            BotItemQuestionItem {
                prompt: "选择执行窗口？".into(),
                options: vec![
                    BotItemQuestionOption {
                        label: "今晚 02:00".into(),
                        detail: Some("低峰期自动执行".into()),
                    },
                    BotItemQuestionOption {
                        label: "周六凌晨".into(),
                        detail: None,
                    },
                ],
                recommended: Some(0),
                multi: false,
            },
            BotItemQuestionItem {
                prompt: "需要通知哪些群组？".into(),
                options: vec![
                    BotItemQuestionOption {
                        label: "DBA".into(),
                        detail: None,
                    },
                    BotItemQuestionOption {
                        label: "SRE".into(),
                        detail: None,
                    },
                ],
                recommended: None,
                multi: true,
            },
        ],
    };

    let created = store
        .create_at(
            &BotItemCreateParams {
                bot_id: bot_id.clone(),
                title: "执行订单表分区迁移".into(),
                description: None,
                done_means: Some("分区表读写验证通过".into()),
                status: Some(BotItemStatus::NeedsYou),
                wait_note: None,
                chat_session_id: Some(ThreadId("sess-extra".into())),
                source: Some(BotItemSource::Manual),
                question: Some(q1),
                close_note: None,
            },
            BotItemActor::Bot {
                session_id: Some(ThreadId("sess-extra".into())),
            },
            10_000,
        )
        .unwrap();
    let first_q_event_id = created.item.question.as_ref().unwrap().event_id.clone();

    let snoozed = store
        .snooze_at(
            &BotItemSnoozeParams {
                bot_id: bot_id.clone(),
                item_id: created.item.id.clone(),
                snoozed_until: Some(50_000),
            },
            11_000,
        )
        .unwrap();
    assert_eq!(snoozed.item.snoozed_until, Some(50_000));
    assert_eq!(snoozed.item.last_activity_at, 10_000);

    let after_plain = store
        .comment_at(
            &BotItemCommentParams {
                bot_id: bot_id.clone(),
                item_id: created.item.id.clone(),
                text: "我先核对一下只读副本延迟".into(),
                plain: true,
                question_event_id: None,
                answers: vec![],
                files: vec![],
            },
            BotItemActor::Owner,
            12_000,
        )
        .unwrap();
    assert_eq!(after_plain.item.status, BotItemStatus::NeedsYou);
    assert_eq!(after_plain.item.snoozed_until, None);
    assert_eq!(
        after_plain.item.question.as_ref().unwrap().event_id,
        first_q_event_id
    );

    let resnoozed = store
        .snooze_at(
            &BotItemSnoozeParams {
                bot_id: bot_id.clone(),
                item_id: created.item.id.clone(),
                snoozed_until: Some(60_000),
            },
            13_000,
        )
        .unwrap();
    assert_eq!(resnoozed.item.snoozed_until, Some(60_000));

    let expired_list = store.list_at(&bot_id, 60_000).unwrap();
    assert_eq!(expired_list[0].snoozed_until, None);

    let _ = store
        .snooze_at(
            &BotItemSnoozeParams {
                bot_id: bot_id.clone(),
                item_id: created.item.id.clone(),
                snoozed_until: Some(90_000),
            },
            61_000,
        )
        .unwrap();

    let updated_q = store
        .update_at(
            &BotItemUpdateParams {
                bot_id: bot_id.clone(),
                item_id: created.item.id.clone(),
                status: Some(BotItemStatus::NeedsYou),
                question: Some(Some(BotItemQuestionInput {
                    context: Some("DBA 反馈今晚窗口有维护冲突，请重新选择：".into()),
                    questions: vec![BotItemQuestionItem {
                        prompt: "改期至哪天？".into(),
                        options: vec![
                            BotItemQuestionOption {
                                label: "明晚 02:00".into(),
                                detail: None,
                            },
                            BotItemQuestionOption {
                                label: "周日 03:00".into(),
                                detail: None,
                            },
                        ],
                        recommended: Some(0),
                        multi: false,
                    }],
                })),
                ..Default::default()
            },
            BotItemActor::Bot {
                session_id: Some(ThreadId("sess-extra".into())),
            },
            62_000,
        )
        .unwrap();
    assert_eq!(updated_q.item.snoozed_until, None);
    let second_q_event_id = updated_q.item.question.as_ref().unwrap().event_id.clone();
    assert_ne!(first_q_event_id, second_q_event_id);

    let conflict = store
        .comment_at(
            &BotItemCommentParams {
                bot_id: bot_id.clone(),
                item_id: created.item.id.clone(),
                text: "今晚 02:00".into(),
                plain: false,
                question_event_id: Some(first_q_event_id),
                answers: vec![],
                files: vec![],
            },
            BotItemActor::Owner,
            63_000,
        )
        .unwrap_err();
    assert_eq!(conflict.kind, BotErrorKind::Conflict);

    let answered = store
        .comment_at(
            &BotItemCommentParams {
                bot_id: bot_id.clone(),
                item_id: created.item.id.clone(),
                text: String::new(),
                plain: false,
                question_event_id: Some(second_q_event_id.clone()),
                answers: vec![BotItemAnswerEntry {
                    prompt: "改期至哪天？".into(),
                    selected: vec!["明晚 02:00".into()],
                    custom_text: Some("执行前先快照".into()),
                    skipped: false,
                }],
                files: vec![],
            },
            BotItemActor::Owner,
            64_000,
        )
        .unwrap();
    assert_eq!(answered.item.status, BotItemStatus::Working);
    assert!(answered.item.question.is_none());
    assert!(answered.events.iter().any(|ev| matches!(
        &ev.event,
        BotItemEventKind::Commented {
            plain: false,
            answered_event_id: Some(eid),
            ..
        } if eid == &second_q_event_id
    )));

    let linked = store
        .link_at(
            &BotItemLinkParams {
                bot_id: bot_id.clone(),
                item_id: "#1".into(),
                kind: BotItemLinkKind::File,
                target: "migrations/001.sql".into(),
                label: Some("迁移脚本".into()),
            },
            BotItemActor::Bot { session_id: None },
            65_000,
        )
        .unwrap();
    assert_eq!(linked.item.links.len(), 1);

    let stale_item = store
        .create_at(
            &BotItemCreateParams {
                bot_id: bot_id.clone(),
                title: "清理历史归档".into(),
                description: None,
                done_means: None,
                status: Some(BotItemStatus::Planned),
                wait_note: None,
                chat_session_id: None,
                source: None,
                question: None,
                close_note: None,
            },
            BotItemActor::Owner,
            1_000,
        )
        .unwrap();
    let batch_after = store
        .cancel_batch_at(
            &BotItemCancelBatchParams {
                bot_id: bot_id.clone(),
                entries: vec![BotItemCancelEntry {
                    item_id: stale_item.item.id.clone(),
                    reason: "超过 15 天无活动".into(),
                }],
            },
            BotItemActor::Owner,
            70_000,
        )
        .unwrap();
    let canceled_stale = batch_after
        .iter()
        .find(|i| i.id == stale_item.item.id)
        .unwrap();
    assert_eq!(canceled_stale.status, BotItemStatus::Canceled);
    assert!(canceled_stale.canceled_by_owner);
    assert_eq!(
        canceled_stale.close_note.as_deref(),
        Some("超过 15 天无活动")
    );

    let fetched = store
        .get_at(
            &BotItemGetParams {
                bot_id,
                item_id: None,
                number: Some(2),
            },
            70_000,
        )
        .unwrap();
    assert_eq!(fetched.item.id, stale_item.item.id);
}

#[test]
fn silent_markers_and_guidelines_behave_as_specified() {
    assert!(is_silent_bot_reply("[[SILENT]]"));
    assert!(is_silent_bot_reply("  [[SILENT]]\n"));
    assert!(is_silent_bot_reply("NO_REPLY"));
    assert!(!is_silent_bot_reply("已完成 [[SILENT]] 并不是纯静默"));

    let guidelines = render_bot_items_guidelines("巡检 & \"Bot\"");
    assert!(guidelines.starts_with("<bot_items_guidelines bot=\"巡检 &amp; &quot;Bot&quot;\">"));
    assert!(guidelines.contains("[[SILENT]]"));
    assert!(guidelines.ends_with("</bot_items_guidelines>"));
}

#[test]
fn owner_canceled_blocks_done_bypass_and_url_link_requires_http_scheme() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("home");
    let bot_id = create_test_bot(&home);
    let store = BotItemsStore::new(home);
    let created = store
        .create(
            &BotItemCreateParams {
                bot_id: bot_id.clone(),
                title: "测试双步绕过".into(),
                description: None,
                done_means: None,
                status: None,
                wait_note: None,
                chat_session_id: None,
                source: None,
                question: None,
                close_note: None,
            },
            BotItemActor::Owner,
        )
        .unwrap();
    store
        .update(
            &BotItemUpdateParams {
                bot_id: bot_id.clone(),
                item_id: created.item.id.clone(),
                expected_version: None,
                title: None,
                description: None,
                done_means: None,
                status: Some(BotItemStatus::Canceled),
                wait_note: None,
                question: None,
                close_note: Some(Some("用户取消".into())),
            },
            BotItemActor::Owner,
        )
        .unwrap();

    let bot_done_err = store
        .update(
            &BotItemUpdateParams {
                bot_id: bot_id.clone(),
                item_id: created.item.id.clone(),
                expected_version: None,
                title: None,
                description: None,
                done_means: None,
                status: Some(BotItemStatus::Done),
                wait_note: None,
                question: None,
                close_note: Some(Some("试图改成已完成再重开".into())),
            },
            BotItemActor::Bot { session_id: None },
        )
        .unwrap_err();
    assert_eq!(bot_done_err.kind, BotErrorKind::InvalidInput);

    let bad_url_err = store
        .link(
            &tiechui_protocol::bot_items::BotItemLinkParams {
                bot_id,
                item_id: created.item.id,
                kind: tiechui_protocol::bot_items::BotItemLinkKind::Url,
                target: "javascript:alert(1)".into(),
                label: None,
            },
            BotItemActor::Owner,
        )
        .unwrap_err();
    assert_eq!(bad_url_err.kind, BotErrorKind::InvalidInput);
}

#[test]
fn waiting_status_expected_version_comment_files_and_closed_journal_work() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("home");
    let bot_id = create_test_bot(&home);
    let store = BotItemsStore::new(home.clone());

    // 2026-12-04T00:00:00Z in ms
    let dec4_2026_ms: u64 = 1_796_342_400_000;

    // waiting requires wait_note and rejects > 200 chars
    assert!(
        store
            .create_at(
                &BotItemCreateParams {
                    bot_id: bot_id.clone(),
                    title: "等待外部审批".into(),
                    description: None,
                    done_means: None,
                    status: Some(BotItemStatus::Waiting),
                    wait_note: None,
                    chat_session_id: None,
                    source: None,
                    question: None,
                    close_note: None,
                },
                BotItemActor::Owner,
                dec4_2026_ms,
            )
            .is_err()
    );
    assert!(
        store
            .create_at(
                &BotItemCreateParams {
                    bot_id: bot_id.clone(),
                    title: "等待外部审批".into(),
                    description: None,
                    done_means: None,
                    status: Some(BotItemStatus::Waiting),
                    wait_note: Some("等".repeat(BOT_ITEM_WAIT_NOTE_MAX_CHARS + 1)),
                    chat_session_id: None,
                    source: None,
                    question: None,
                    close_note: None,
                },
                BotItemActor::Owner,
                dec4_2026_ms,
            )
            .is_err()
    );

    let waiting = store
        .create_at(
            &BotItemCreateParams {
                bot_id: bot_id.clone(),
                title: "等待上游镜像发布".into(),
                description: None,
                done_means: Some("构建镜像拉取成功".into()),
                status: Some(BotItemStatus::Waiting),
                wait_note: Some("等待上游发布 v2.4 镜像 tag".into()),
                chat_session_id: None,
                source: None,
                question: None,
                close_note: None,
            },
            BotItemActor::Bot { session_id: None },
            dec4_2026_ms,
        )
        .unwrap();
    assert_eq!(waiting.item.status, BotItemStatus::Waiting);
    assert_eq!(
        waiting.item.wait_note.as_deref(),
        Some("等待上游发布 v2.4 镜像 tag")
    );
    assert_eq!(waiting.item.version, 1);

    // Optimistic locking conflict
    let stale_err = store
        .update_at(
            &BotItemUpdateParams {
                bot_id: bot_id.clone(),
                item_id: "#1".into(),
                expected_version: Some(99),
                status: Some(BotItemStatus::Working),
                ..Default::default()
            },
            BotItemActor::Owner,
            dec4_2026_ms + 1_000,
        )
        .unwrap_err();
    assert_eq!(stale_err.kind, BotErrorKind::VersionConflict);

    // Matching expected_version transitions out of waiting and clears wait_note
    let working = store
        .update_at(
            &BotItemUpdateParams {
                bot_id: bot_id.clone(),
                item_id: "#1".into(),
                expected_version: Some(1),
                status: Some(BotItemStatus::Working),
                ..Default::default()
            },
            BotItemActor::Owner,
            dec4_2026_ms + 2_000,
        )
        .unwrap();
    assert_eq!(working.item.status, BotItemStatus::Working);
    assert_eq!(working.item.wait_note, None);
    assert_eq!(working.item.version, 2);

    // Comment files limit (>20 rejected) & valid deduped attachment
    let too_many_files: Vec<String> = (0..=BOT_ITEM_COMMENT_FILES_MAX_COUNT)
        .map(|i| format!("logs/file-{i}.txt"))
        .collect();
    assert!(
        store
            .comment_at(
                &BotItemCommentParams {
                    bot_id: bot_id.clone(),
                    item_id: "#1".into(),
                    text: "太多附件".into(),
                    plain: true,
                    question_event_id: None,
                    answers: vec![],
                    files: too_many_files,
                },
                BotItemActor::Owner,
                dec4_2026_ms + 3_000,
            )
            .is_err()
    );
    let commented = store
        .comment_at(
            &BotItemCommentParams {
                bot_id: bot_id.clone(),
                item_id: "#1".into(),
                text: "附上构建日志".into(),
                plain: true,
                question_event_id: None,
                answers: vec![],
                files: vec![
                    "logs/build.log".into(),
                    "logs/build.log".into(),
                    "docs/release.md".into(),
                ],
            },
            BotItemActor::Owner,
            dec4_2026_ms + 4_000,
        )
        .unwrap();
    assert!(commented.events.iter().any(|ev| matches!(
        &ev.event,
        BotItemEventKind::Commented { files, .. }
            if files == &vec!["logs/build.log".to_owned(), "docs/release.md".to_owned()]
    )));

    // Closing appends deduplicated journal entry
    let done = store
        .update_at(
            &BotItemUpdateParams {
                bot_id: bot_id.clone(),
                item_id: "#1".into(),
                status: Some(BotItemStatus::Done),
                close_note: Some(Some("镜像已验证通过".into())),
                ..Default::default()
            },
            BotItemActor::Bot { session_id: None },
            dec4_2026_ms + 5_000,
        )
        .unwrap();
    assert_eq!(done.item.status, BotItemStatus::Done);
    let journal_path = home.join("bots/ops-assistant/memory/journal/2026-12.md");
    let journal_text = fs::read_to_string(&journal_path).unwrap();
    assert_eq!(
        journal_text,
        "- 2026-12-04 | #1 | done | 等待上游镜像发布\n"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(&journal_path).unwrap().permissions().mode() & 0o7777;
        assert_eq!(mode, 0o600);
    }

    // Reopen and close again on the same day -> journal stays deduplicated
    let _ = store
        .update_at(
            &BotItemUpdateParams {
                bot_id: bot_id.clone(),
                item_id: "#1".into(),
                status: Some(BotItemStatus::Working),
                ..Default::default()
            },
            BotItemActor::Owner,
            dec4_2026_ms + 6_000,
        )
        .unwrap();
    let _ = store
        .update_at(
            &BotItemUpdateParams {
                bot_id,
                item_id: "#1".into(),
                status: Some(BotItemStatus::Done),
                ..Default::default()
            },
            BotItemActor::Owner,
            dec4_2026_ms + 7_000,
        )
        .unwrap();
    let journal_after = fs::read_to_string(&journal_path).unwrap();
    assert_eq!(
        journal_after,
        "- 2026-12-04 | #1 | done | 等待上游镜像发布\n"
    );
}

#[test]
fn stale_detection_and_cancel_stale_respect_thresholds_active_links_snooze_and_journal() {
    use tiechui_protocol::bot_items::BOT_ITEM_DAY_MS;

    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("home");
    let bot_id = create_test_bot(&home);
    let store = BotItemsStore::new(home.clone());

    let t0 = 1_796_000_000_000_u64;
    let create = |title: &str, status: BotItemStatus, wait_note: Option<&str>, at: u64| {
        store
            .create_at(
                &BotItemCreateParams {
                    bot_id: bot_id.clone(),
                    title: title.into(),
                    description: None,
                    done_means: None,
                    status: Some(status),
                    wait_note: wait_note.map(str::to_owned),
                    chat_session_id: None,
                    source: None,
                    question: None,
                    close_note: None,
                },
                BotItemActor::Owner,
                at,
            )
            .unwrap()
            .item
    };

    let planned_stale = create("planned-15d", BotItemStatus::Planned, None, t0);
    let planned_fresh = create(
        "planned-14d",
        BotItemStatus::Planned,
        None,
        t0 + BOT_ITEM_DAY_MS + 1,
    );
    let working_stale = create(
        "working-5d",
        BotItemStatus::Working,
        None,
        t0 + 10 * BOT_ITEM_DAY_MS,
    );
    let working_active = create(
        "working-active-10d",
        BotItemStatus::Working,
        None,
        t0 + 5 * BOT_ITEM_DAY_MS,
    );
    let _ = store
        .link_at(
            &BotItemLinkParams {
                bot_id: bot_id.clone(),
                item_id: working_active.id.clone(),
                kind: BotItemLinkKind::Session,
                target: "sess-1/sub-active".into(),
                label: None,
            },
            BotItemActor::Bot { session_id: None },
            t0 + 5 * BOT_ITEM_DAY_MS,
        )
        .unwrap();
    let waiting_stale = create(
        "waiting-6d",
        BotItemStatus::Waiting,
        Some("等待上游 PR"),
        t0 + 9 * BOT_ITEM_DAY_MS,
    );
    let needs_you_stale = create(
        "needs-you-5d",
        BotItemStatus::NeedsYou,
        None,
        t0 + 10 * BOT_ITEM_DAY_MS,
    );
    let snoozed_old = create(
        "working-snoozed",
        BotItemStatus::Working,
        None,
        t0 + 5 * BOT_ITEM_DAY_MS,
    );
    let now = t0 + 15 * BOT_ITEM_DAY_MS;
    let _ = store
        .snooze_at(
            &BotItemSnoozeParams {
                bot_id: bot_id.clone(),
                item_id: snoozed_old.id.clone(),
                snoozed_until: Some(now + 10_000),
            },
            now - 1_000,
        )
        .unwrap();

    let listed = store.list_at(&bot_id, now).unwrap();
    let stale_for = |id: &str| listed.iter().find(|i| i.id == id).unwrap().stale_days;
    assert_eq!(stale_for(&planned_stale.id), Some(15));
    assert_eq!(stale_for(&planned_fresh.id), None);
    assert_eq!(stale_for(&working_stale.id), Some(5));
    assert_eq!(stale_for(&waiting_stale.id), Some(5));
    assert_eq!(stale_for(&needs_you_stale.id), Some(5));
    assert_eq!(stale_for(&snoozed_old.id), None);

    let outcome = store
        .cancel_stale_at(&bot_id, BotItemActor::Owner, now, |target| {
            target == "sess-1/sub-active"
        })
        .unwrap();
    assert!(outcome.changed);
    assert_eq!(outcome.canceled_ids.len(), 4);
    assert!(outcome.canceled_ids.contains(&planned_stale.id));
    assert!(outcome.canceled_ids.contains(&working_stale.id));
    assert!(outcome.canceled_ids.contains(&waiting_stale.id));
    assert!(outcome.canceled_ids.contains(&needs_you_stale.id));
    assert!(!outcome.canceled_ids.contains(&working_active.id));
    assert!(!outcome.canceled_ids.contains(&snoozed_old.id));

    let after = store.list_at(&bot_id, now).unwrap();
    let by_id = |id: &str| after.iter().find(|i| i.id == id).unwrap();
    assert_eq!(by_id(&planned_stale.id).status, BotItemStatus::Canceled);
    assert!(by_id(&planned_stale.id).canceled_by_owner);
    assert_eq!(
        by_id(&planned_stale.id).close_note.as_deref(),
        Some("超过 15 天无活动")
    );
    assert_eq!(by_id(&waiting_stale.id).wait_note, None);
    assert_eq!(
        by_id(&waiting_stale.id).close_note.as_deref(),
        Some("超过 5 天无活动")
    );
    assert_eq!(by_id(&working_active.id).status, BotItemStatus::Working);
    assert_eq!(by_id(&snoozed_old.id).status, BotItemStatus::Working);

    let items_json = fs::read_to_string(home.join("bots/ops-assistant/items.json")).unwrap();
    assert!(!items_json.contains("stale_days"));

    let journal_dir = home.join("bots/ops-assistant/memory/journal");
    let journal_entries: String = fs::read_dir(&journal_dir)
        .unwrap()
        .map(|entry| fs::read_to_string(entry.unwrap().path()).unwrap())
        .collect();
    assert!(journal_entries.contains("| canceled | planned-15d"));
    assert!(journal_entries.contains("| canceled | working-5d"));
    assert!(journal_entries.contains("| canceled | waiting-6d"));
    assert!(journal_entries.contains("| canceled | needs-you-5d"));

    let second = store
        .cancel_stale_at(&bot_id, BotItemActor::Owner, now, |target| {
            target == "sess-1/sub-active"
        })
        .unwrap();
    assert!(second.canceled_ids.is_empty());
    assert!(!second.changed);
}
