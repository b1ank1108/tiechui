//! One session's state as its events leave it, so a client that connects late, or again,
//! starts from a snapshot instead of the session's whole history.

use std::collections::HashMap;

use tiechui_core::SessionProjection;
pub(super) use tiechui_core::is_btw_settled;
use tiechui_protocol::app::LiveState;
use tiechui_protocol::{ApprovalId, BtwView, Event, EventKind, SessionEpoch, SubmissionId, TurnId};

use super::textgen::InitialTitleTrigger;

#[derive(Default)]
struct TrackedSubmission {
    seen: u32,
    rebuilt: bool,
}

#[derive(Default)]
pub(super) struct Projection {
    pub seq: u64,
    core: SessionProjection,
    pending_ready: Option<SessionEpoch>,
    tracked_submissions: HashMap<SubmissionId, TrackedSubmission>,
    initial_title: InitialTitleTrigger,
}

impl Projection {
    pub fn epoch(&self) -> SessionEpoch {
        self.core.epoch
    }

    pub fn set_epoch(&mut self, epoch: SessionEpoch) {
        self.core.set_epoch(epoch);
    }

    pub fn state(&self) -> LiveState {
        self.core.state()
    }

    /// Whether a turn, a side reply, an approval, a compaction or queued input is under way.
    pub fn busy(&self) -> bool {
        self.core.busy()
    }

    pub(super) fn has_pending_approval(&self) -> bool {
        self.core.has_pending_approval()
    }

    pub(super) fn has_active_subagent(&self) -> bool {
        if let Some(data) = self.core.extension_data(tiechui_protocol::SUBAGENTS_EVENT)
            && let Ok(view) =
                serde_json::from_value::<tiechui_protocol::SubagentsView>(data.clone())
            && view
                .records
                .iter()
                .any(|record| record.tasks.iter().any(|task| task.state.active()))
        {
            return true;
        }
        let mut external_states: HashMap<String, tiechui_protocol::SubagentState> = HashMap::new();
        for ev in self.core.snapshot() {
            match &ev.event {
                EventKind::ThreadStarted { thread, .. } => {
                    for turn in &thread.turns {
                        for item in &turn.items {
                            if let Some(status) = tiechui_protocol::SubagentStatus::from_item(item)
                            {
                                external_states.insert(status.agent_id, status.state);
                            }
                        }
                    }
                }
                EventKind::TurnStarted { turn } | EventKind::TurnCompleted { turn } => {
                    for item in &turn.items {
                        if let Some(status) = tiechui_protocol::SubagentStatus::from_item(item) {
                            external_states.insert(status.agent_id, status.state);
                        }
                    }
                }
                EventKind::ItemStarted { item, .. } | EventKind::ItemCompleted { item, .. } => {
                    if let Some(status) = tiechui_protocol::SubagentStatus::from_item(item) {
                        external_states.insert(status.agent_id, status.state);
                    }
                }
                _ => {}
            }
        }
        external_states.values().any(|state| {
            matches!(
                state,
                tiechui_protocol::SubagentState::Running | tiechui_protocol::SubagentState::Waiting
            )
        })
    }

    pub(super) fn side_busy(&self) -> bool {
        self.core.side_busy()
    }

    pub(super) fn btw_view(&self) -> Option<BtwView> {
        self.core.btw_view()
    }

    pub(super) fn extension_data(&self, name: &str) -> Option<&serde_json::Value> {
        self.core.extension_data(name)
    }

    pub(super) fn has_command(&self, name: &str) -> bool {
        self.core.has_command(name)
    }

    pub(super) fn track_submission(&mut self, id: SubmissionId) {
        self.tracked_submissions
            .insert(id, TrackedSubmission::default());
    }

    pub(super) fn submission_ready(
        &self,
        id: &SubmissionId,
        emitted: u32,
        target: (u64, u64),
    ) -> bool {
        let Some(tracked) = self.tracked_submissions.get(id) else {
            return false;
        };
        tracked.seen >= emitted || (tracked.rebuilt && self.core.watermark() >= target)
    }

    pub(super) fn untrack_submission(&mut self, id: &SubmissionId) {
        self.tracked_submissions.remove(id);
    }

    pub(super) fn pending_approval_turn(
        &self,
        approval_id: &ApprovalId,
    ) -> Option<Option<&TurnId>> {
        self.core.pending_approval_turn(approval_id)
    }

    fn bump_tracked(&mut self, event: &Event) {
        if let Some(sub_id) = &event.submission_id
            && let Some(tracked) = self.tracked_submissions.get_mut(sub_id)
        {
            tracked.seen += 1;
        }
    }

    /// Numbers the event and folds it in.
    pub fn apply(&mut self, event: &Event) -> u64 {
        self.seq += 1;
        self.bump_tracked(event);
        if matches!(&event.event, EventKind::ThreadStarted { .. }) {
            self.pending_ready = Some(event.epoch);
        }
        self.core.apply(event);
        self.seq
    }

    /// Replaces the folded state with an authoritative snapshot after broadcast lag.
    pub fn rebuild_from(&mut self, core: SessionProjection) -> (u64, Option<SessionEpoch>) {
        self.seq += 1;
        self.core = core;
        for tracked in self.tracked_submissions.values_mut() {
            tracked.rebuilt = true;
        }
        let ready = (self.core.has_started() && self.core.has_retry_event()).then(|| {
            self.pending_ready = None;
            self.core.epoch
        });
        (self.seq, ready)
    }

    pub(super) fn take_ready(&mut self, event: &Event) -> Option<SessionEpoch> {
        matches!(event.event, EventKind::RetryAvailable { .. })
            .then(|| self.pending_ready.take_if(|epoch| *epoch == event.epoch))
            .flatten()
    }

    /// Events that rebuild the current state, in an order a client can apply.
    pub fn snapshot(&self) -> Vec<Event> {
        self.core.snapshot()
    }

    pub(super) fn take_initial_title_trigger(&mut self, event: &Event) -> Option<(String, String)> {
        self.initial_title.take(event)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use serde_json::json;
    use tiechui_protocol::{
        ApprovalId, ApprovalRequest, BTW_EVENT, BtwEvent, Item, ItemId, KnownItem, Thread,
        ThreadId, Turn, TurnId, TurnStatus,
    };

    fn event(kind: EventKind) -> Event {
        Event {
            submission_id: None,
            thread_id: ThreadId("t".into()),
            epoch: SessionEpoch(1),
            event: kind,
        }
    }

    fn turn(status: TurnStatus, items: Vec<Item>) -> Turn {
        Turn {
            id: TurnId("turn".into()),
            status,
            items,
            started_at: 1,
            ended_at: None,
            error: None,
            model: None,
        }
    }

    fn text(id: &str, text: &str) -> Item {
        Item::Known(KnownItem::AssistantMessage {
            id: ItemId(id.into()),
            text: text.into(),
        })
    }

    fn delta(id: &str, delta: &str) -> EventKind {
        EventKind::ItemDelta {
            turn_id: TurnId("turn".into()),
            item_id: ItemId(id.into()),
            delta: delta.into(),
        }
    }

    #[test]
    fn snapshot_merges_text_replaces_progress_and_tracks_state() {
        let mut p = Projection::default();
        p.apply(&event(EventKind::ThreadStarted {
            thread: Thread {
                id: ThreadId("t".into()),
                epoch: SessionEpoch(1),
                turns: vec![],
            },
            replay: false,
        }));
        p.apply(&event(EventKind::QueueUpdated {
            steering: vec![],
            follow_up: vec![],
        }));
        p.apply(&event(EventKind::TurnStarted {
            turn: turn(TurnStatus::InProgress, vec![]),
        }));
        p.apply(&event(EventKind::ItemStarted {
            turn_id: TurnId("turn".into()),
            item: text("a", ""),
        }));
        p.apply(&event(delta("a", "hel")));
        p.apply(&event(delta("a", "lo")));
        p.apply(&event(delta("r", "{\"n\":1}")));
        p.apply(&event(delta("r", "{\"n\":2}")));
        assert_eq!(p.state(), LiveState::Running);
        let snapshot = p.snapshot();
        assert_eq!(snapshot.len(), 6);
        assert!(
            matches!(&snapshot[4].event, EventKind::ItemDelta { delta, .. } if delta == "hello")
        );
        assert!(
            matches!(&snapshot[5].event, EventKind::ItemDelta { delta, .. } if delta == "{\"n\":2}")
        );

        p.apply(&event(EventKind::ItemCompleted {
            turn_id: TurnId("turn".into()),
            item: text("a", "hello"),
        }));
        assert_eq!(p.snapshot().len(), 5);
        p.apply(&event(EventKind::ApprovalRequested {
            turn_id: None,
            approval_id: ApprovalId("x".into()),
            request: ApprovalRequest::Information {
                title: "t".into(),
                text: "t".into(),
            },
        }));
        assert_eq!(p.state(), LiveState::Waiting);
        p.apply(&event(EventKind::ApprovalResolved {
            approval_id: ApprovalId("x".into()),
        }));
        p.apply(&event(EventKind::Error {
            message: "boom".into(),
        }));
        p.apply(&event(EventKind::TurnCompleted {
            turn: turn(TurnStatus::Failed, vec![text("a", "hello")]),
        }));
        let seq = p.apply(&event(EventKind::RetryAvailable { available: true }));
        assert_eq!((seq, p.state()), (14, LiveState::Failed));
        let snapshot = p.snapshot();
        assert_eq!(snapshot.len(), 4);
        assert!(
            matches!(&snapshot[0].event, EventKind::ThreadStarted { thread, .. } if thread.turns.len() == 1)
        );
        assert_eq!(
            serde_json::to_value(&snapshot[2].event).unwrap(),
            json!({"kind": "retry_available", "available": true})
        );
        assert!(matches!(&snapshot[3].event, EventKind::Error { message } if message == "boom"));
    }

    #[test]
    fn snapshot_session_carries_the_latest_usage() {
        use tiechui_protocol::{ModelInfo, ThinkingLevel, TokenUsage};

        let usage = |input| TokenUsage {
            input,
            output: input / 50,
            ..Default::default()
        };
        let mut p = Projection::default();
        p.apply(&event(EventKind::SessionUpdated {
            model: ModelInfo {
                provider: "fixture".into(),
                id: "model".into(),
                context_window: 200000,
                reasoning: false,
                thinking_levels: vec![ThinkingLevel::Off],
            },
            thinking: ThinkingLevel::Off,
            context: None,
            total: TokenUsage::default(),
        }));
        for total in [100, 200] {
            p.apply(&event(EventKind::TokenUsageUpdated {
                turn_id: TurnId("turn".into()),
                last: usage(100),
                total: usage(total),
                turn_total: Some(usage(total)),
            }));
        }
        let snapshot = p.snapshot();
        assert!(matches!(
            &snapshot[..],
            [
                Event {
                    event: EventKind::TokenUsageUpdated {
                        turn_id,
                        last,
                        total: usage_total,
                        turn_total: Some(turn_total),
                    },
                    ..
                },
                Event {
                    event: EventKind::SessionUpdated { context: Some(context), total, .. },
                    ..
                },
            ] if turn_id == &TurnId("turn".into())
                && *last == usage(100)
                && *usage_total == usage(200)
                && *turn_total == usage(200)
                && *context == usage(100)
                && *total == usage(200)
        ));
    }

    fn user(id: &str, parts: &[&str]) -> Item {
        Item::Known(KnownItem::UserMessage {
            id: ItemId(id.into()),
            content: parts
                .iter()
                .map(|part| tiechui_protocol::InputContent::Text {
                    text: (*part).into(),
                })
                .collect(),
            client_id: None,
        })
    }

    #[test]
    fn initial_title_trigger_extracts_opening_prompt_and_locks_once() {
        let empty_thread = || Thread {
            id: ThreadId("t".into()),
            epoch: SessionEpoch(1),
            turns: vec![],
        };

        let mut fresh = Projection::default();
        assert_eq!(
            fresh.take_initial_title_trigger(&event(EventKind::ThreadStarted {
                thread: empty_thread(),
                replay: false,
            })),
            None
        );
        assert_eq!(
            fresh.take_initial_title_trigger(&event(EventKind::TurnCompleted {
                turn: turn(TurnStatus::Failed, vec![user("u0", &["failed"])]),
            })),
            None
        );
        assert_eq!(
            fresh.take_initial_title_trigger(&event(EventKind::TurnCompleted {
                turn: turn(
                    TurnStatus::Completed,
                    vec![
                        user("u1", &["首轮主问题", "补充上下文"]),
                        text("a1", "先检查配置"),
                        user("u2", &["中途 steer 提示"]),
                        text("a2", "已定位根因"),
                    ]
                ),
            })),
            Some((
                "首轮主问题\n补充上下文".into(),
                "先检查配置\n\n已定位根因".into()
            ))
        );
        assert_eq!(
            fresh.take_initial_title_trigger(&event(EventKind::TurnCompleted {
                turn: turn(TurnStatus::Completed, vec![user("u3", &["第二轮"])]),
            })),
            None
        );

        let mut blank_first = Projection::default();
        blank_first.take_initial_title_trigger(&event(EventKind::ThreadStarted {
            thread: empty_thread(),
            replay: false,
        }));
        assert_eq!(
            blank_first.take_initial_title_trigger(&event(EventKind::TurnCompleted {
                turn: turn(
                    TurnStatus::Completed,
                    vec![user("u1", &["   "]), user("u2", &["hook 注入提示"])]
                ),
            })),
            None
        );
        assert_eq!(
            blank_first.take_initial_title_trigger(&event(EventKind::TurnCompleted {
                turn: turn(TurnStatus::Completed, vec![user("u3", &["第二轮"])]),
            })),
            None
        );

        let mut replayed = Projection::default();
        assert_eq!(
            replayed.take_initial_title_trigger(&event(EventKind::ThreadStarted {
                thread: empty_thread(),
                replay: true,
            })),
            None
        );
        assert_eq!(
            replayed.take_initial_title_trigger(&event(EventKind::ThreadStarted {
                thread: empty_thread(),
                replay: false,
            })),
            None
        );
        assert_eq!(
            replayed.take_initial_title_trigger(&event(EventKind::TurnCompleted {
                turn: turn(TurnStatus::Completed, vec![user("u1", &["不生成"])]),
            })),
            None
        );

        let mut resumed = Projection::default();
        assert_eq!(
            resumed.take_initial_title_trigger(&event(EventKind::ThreadStarted {
                thread: Thread {
                    turns: vec![turn(TurnStatus::Completed, vec![])],
                    ..empty_thread()
                },
                replay: false,
            })),
            None
        );
        assert_eq!(
            resumed.take_initial_title_trigger(&event(EventKind::TurnCompleted {
                turn: turn(TurnStatus::Completed, vec![user("u2", &["恢复会话"])]),
            })),
            None
        );
    }

    #[test]
    fn btw_projection_tracks_busy_preserves_view_and_scopes_side_approvals() {
        use tiechui_protocol::{ModelInfo, ThinkingLevel, TokenUsage};

        let side_view = |busy: bool| BtwView {
            id: "side-7".into(),
            model: ModelInfo {
                provider: "alpha".into(),
                id: "main".into(),
                context_window: 128000,
                reasoning: false,
                thinking_levels: vec![ThinkingLevel::Off],
            },
            thinking: ThinkingLevel::Off,
            messages: vec![],
            busy,
            context: None,
            total: TokenUsage::default(),
            notice: None,
        };

        let mut p = Projection::default();
        p.apply(&event(EventKind::ThreadStarted {
            thread: Thread {
                id: ThreadId("t".into()),
                epoch: SessionEpoch(1),
                turns: vec![],
            },
            replay: false,
        }));
        assert!(!p.busy());

        p.apply(&event(EventKind::Extension {
            name: BTW_EVENT.into(),
            data: serde_json::to_value(BtwEvent::Update {
                view: side_view(true),
                open: true,
            })
            .unwrap(),
        }));
        assert!(p.busy());
        assert_eq!(p.state(), LiveState::Idle);
        assert_eq!(p.btw_view().unwrap().id, "side-7");

        p.apply(&event(EventKind::Extension {
            name: BTW_EVENT.into(),
            data: serde_json::to_value(BtwEvent::Models {
                models: vec![],
                current: None,
            })
            .unwrap(),
        }));
        assert_eq!(p.btw_view().unwrap().id, "side-7");

        let side_perm = event(EventKind::ApprovalRequested {
            turn_id: Some(TurnId("side-7".into())),
            approval_id: ApprovalId("a-side".into()),
            request: ApprovalRequest::Permission {
                actor: None,
                call_id: "command-side-7-call_w1".into(),
                tool: "write".into(),
                arguments: json!({}),
                surface: "write".into(),
                values: vec![],
                matched_pattern: None,
                origin: "direct".into(),
                session_patterns: vec![],
                preview: None,
            },
        });
        p.apply(&side_perm);
        assert_eq!(
            p.pending_approval_turn(&ApprovalId("a-side".into())),
            Some(Some(&TurnId("side-7".into())))
        );
        assert_eq!(p.state(), LiveState::Idle);
        assert!(p.busy());

        p.apply(&event(EventKind::TurnStarted {
            turn: turn(TurnStatus::InProgress, vec![]),
        }));
        assert_eq!(p.state(), LiveState::Running);
        p.apply(&event(EventKind::TurnCompleted {
            turn: turn(TurnStatus::Completed, vec![]),
        }));
        p.apply(&event(EventKind::ApprovalResolved {
            approval_id: ApprovalId("a-side".into()),
        }));
        p.apply(&event(EventKind::Extension {
            name: BTW_EVENT.into(),
            data: serde_json::to_value(BtwEvent::Update {
                view: side_view(false),
                open: false,
            })
            .unwrap(),
        }));
        assert!(!p.busy());

        p.apply(&event(EventKind::Extension {
            name: BTW_EVENT.into(),
            data: serde_json::to_value(BtwEvent::Closed).unwrap(),
        }));
        assert!(p.btw_view().is_none());
    }

    #[test]
    fn snapshot_preserves_distinct_error_per_failed_turn() {
        let mut p = Projection::default();
        p.apply(&event(EventKind::ThreadStarted {
            thread: Thread {
                id: ThreadId("t".into()),
                epoch: SessionEpoch(1),
                turns: vec![],
            },
            replay: false,
        }));
        for (id, message) in [("t1", "first failure"), ("t2", "second failure")] {
            p.apply(&event(EventKind::TurnStarted {
                turn: Turn {
                    id: TurnId(id.into()),
                    status: TurnStatus::InProgress,
                    items: vec![],
                    started_at: 1,
                    ended_at: None,
                    error: None,
                    model: None,
                },
            }));
            p.apply(&event(EventKind::Error {
                message: message.into(),
            }));
            p.apply(&event(EventKind::TurnCompleted {
                turn: Turn {
                    id: TurnId(id.into()),
                    status: TurnStatus::Failed,
                    items: vec![],
                    started_at: 1,
                    ended_at: Some(2),
                    error: Some(message.into()),
                    model: None,
                },
            }));
        }
        let snapshot = p.snapshot();
        let EventKind::ThreadStarted { thread, .. } = &snapshot[0].event else {
            panic!("expected ThreadStarted first: {snapshot:?}");
        };
        assert_eq!(
            thread
                .turns
                .iter()
                .map(|t| (t.id.0.as_str(), t.status, t.error.as_deref()))
                .collect::<Vec<_>>(),
            vec![
                ("t1", TurnStatus::Failed, Some("first failure")),
                ("t2", TurnStatus::Failed, Some("second failure")),
            ]
        );
    }

    #[test]
    fn snapshot_replays_per_turn_usage_in_order_handles_active_turn_and_resets_on_thread_started() {
        use tiechui_protocol::{ModelInfo, ThinkingLevel, TokenUsage};

        let usage = |input, output| TokenUsage {
            input,
            output,
            ..Default::default()
        };
        let make_turn = |id: &str, status: TurnStatus| Turn {
            id: TurnId(id.into()),
            status,
            items: vec![],
            started_at: 1,
            ended_at: (status != TurnStatus::InProgress).then_some(2),
            error: None,
            model: None,
        };
        let model = ModelInfo {
            provider: "fixture".into(),
            id: "model".into(),
            context_window: 200000,
            reasoning: false,
            thinking_levels: vec![ThinkingLevel::Off],
        };

        let mut p = Projection::default();
        p.apply(&event(EventKind::ThreadStarted {
            thread: Thread {
                id: ThreadId("t".into()),
                epoch: SessionEpoch(1),
                turns: vec![],
            },
            replay: false,
        }));
        p.apply(&event(EventKind::SessionUpdated {
            model: model.clone(),
            thinking: ThinkingLevel::Off,
            context: None,
            total: TokenUsage::default(),
        }));

        p.apply(&event(EventKind::TurnStarted {
            turn: make_turn("t1", TurnStatus::InProgress),
        }));
        p.apply(&event(EventKind::TokenUsageUpdated {
            turn_id: TurnId("t1".into()),
            last: usage(100, 10),
            total: usage(100, 10),
            turn_total: Some(usage(100, 10)),
        }));
        p.apply(&event(EventKind::TokenUsageUpdated {
            turn_id: TurnId("t1".into()),
            last: usage(200, 20),
            total: usage(300, 30),
            turn_total: Some(usage(300, 30)),
        }));
        p.apply(&event(EventKind::TurnCompleted {
            turn: make_turn("t1", TurnStatus::Completed),
        }));

        p.apply(&event(EventKind::TurnStarted {
            turn: make_turn("t2", TurnStatus::InProgress),
        }));
        p.apply(&event(EventKind::TokenUsageUpdated {
            turn_id: TurnId("t2".into()),
            last: usage(400, 40),
            total: usage(700, 70),
            turn_total: Some(usage(400, 40)),
        }));
        p.apply(&event(EventKind::TurnCompleted {
            turn: make_turn("t2", TurnStatus::Completed),
        }));

        p.apply(&event(EventKind::TurnStarted {
            turn: make_turn("t3", TurnStatus::InProgress),
        }));
        p.apply(&event(EventKind::TokenUsageUpdated {
            turn_id: TurnId("t3".into()),
            last: usage(500, 50),
            total: usage(1200, 120),
            turn_total: Some(usage(500, 50)),
        }));

        let mid = p.snapshot();
        let kinds: Vec<_> = mid
            .iter()
            .map(|e| match &e.event {
                EventKind::ThreadStarted { .. } => "thread".to_owned(),
                EventKind::TokenUsageUpdated {
                    turn_id,
                    last,
                    total,
                    ..
                } => format!("usage:{}:{}:{}", turn_id.0, last.input, total.input),
                EventKind::SessionUpdated { context, total, .. } => {
                    format!("session:{}:{}", context.map_or(0, |u| u.input), total.input)
                }
                EventKind::TurnStarted { turn } => format!("start:{}", turn.id.0),
                other => format!("{other:?}"),
            })
            .collect();
        assert_eq!(
            kinds,
            vec![
                "thread",
                "usage:t1:200:300",
                "usage:t2:400:700",
                "session:400:700",
                "start:t3",
                "usage:t3:500:1200",
            ]
        );

        p.apply(&event(EventKind::TurnCompleted {
            turn: make_turn("t3", TurnStatus::Completed),
        }));
        let after = p.snapshot();
        let after_kinds: Vec<_> = after
            .iter()
            .map(|e| match &e.event {
                EventKind::ThreadStarted { .. } => "thread".to_owned(),
                EventKind::TokenUsageUpdated {
                    turn_id,
                    last,
                    total,
                    ..
                } => format!("usage:{}:{}:{}", turn_id.0, last.input, total.input),
                EventKind::SessionUpdated { context, total, .. } => {
                    format!("session:{}:{}", context.map_or(0, |u| u.input), total.input)
                }
                other => format!("{other:?}"),
            })
            .collect();
        assert_eq!(
            after_kinds,
            vec![
                "thread",
                "usage:t1:200:300",
                "usage:t2:400:700",
                "usage:t3:500:1200",
                "session:500:1200",
            ]
        );

        p.apply(&event(EventKind::ThreadStarted {
            thread: Thread {
                id: ThreadId("t".into()),
                epoch: SessionEpoch(2),
                turns: vec![],
            },
            replay: true,
        }));
        assert!(
            !p.snapshot()
                .iter()
                .any(|e| matches!(e.event, EventKind::TokenUsageUpdated { .. }))
        );
    }

    #[test]
    fn snapshot_preserves_compaction_none_context_after_compaction_usage() {
        use tiechui_protocol::{ModelInfo, ThinkingLevel, TokenUsage};

        let usage = |input| TokenUsage {
            input,
            ..Default::default()
        };
        let make_turn = |id: &str, status: TurnStatus| Turn {
            id: TurnId(id.into()),
            status,
            items: vec![],
            started_at: 1,
            ended_at: (status != TurnStatus::InProgress).then_some(2),
            error: None,
            model: None,
        };
        let model = ModelInfo {
            provider: "fixture".into(),
            id: "model".into(),
            context_window: 200000,
            reasoning: false,
            thinking_levels: vec![ThinkingLevel::Off],
        };

        let mut p = Projection::default();
        p.apply(&event(EventKind::ThreadStarted {
            thread: Thread {
                id: ThreadId("t".into()),
                epoch: SessionEpoch(1),
                turns: vec![],
            },
            replay: false,
        }));
        p.apply(&event(EventKind::SessionUpdated {
            model: model.clone(),
            thinking: ThinkingLevel::Off,
            context: None,
            total: TokenUsage::default(),
        }));
        p.apply(&event(EventKind::TurnStarted {
            turn: make_turn("t1", TurnStatus::InProgress),
        }));
        p.apply(&event(EventKind::TokenUsageUpdated {
            turn_id: TurnId("t1".into()),
            last: usage(100),
            total: usage(100),
            turn_total: Some(usage(100)),
        }));
        p.apply(&event(EventKind::TurnCompleted {
            turn: make_turn("t1", TurnStatus::Completed),
        }));
        p.apply(&event(EventKind::TurnStarted {
            turn: make_turn("cmp", TurnStatus::InProgress),
        }));
        p.apply(&event(EventKind::TokenUsageUpdated {
            turn_id: TurnId("cmp".into()),
            last: usage(50),
            total: usage(150),
            turn_total: Some(usage(50)),
        }));
        p.apply(&event(EventKind::SessionUpdated {
            model,
            thinking: ThinkingLevel::Off,
            context: None,
            total: usage(150),
        }));
        p.apply(&event(EventKind::TurnCompleted {
            turn: make_turn("cmp", TurnStatus::Completed),
        }));

        let snap = p.snapshot();
        let session = snap
            .iter()
            .find_map(|e| match &e.event {
                EventKind::SessionUpdated { context, total, .. } => Some((*context, *total)),
                _ => None,
            })
            .unwrap();
        assert_eq!(session, (None, usage(150)));
    }
}
