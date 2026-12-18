use std::collections::HashMap;
use std::sync::Arc;
use std::time::Instant;

use futures::{FutureExt, StreamExt, future::BoxFuture, stream::FuturesOrdered};
use serde::{Deserialize, Serialize};
use serde_json::json;
use tiechui_protocol::workspace::{
    GitHubUnavailable, PULL_REQUEST_EVENT, PullRequestDetails, TurnPullRequest,
};
use tiechui_protocol::{
    Event, EventKind, Item, ItemId, KnownItem, SessionEpoch, Thread, Turn, TurnId,
};
use tiechui_workspace::github::{self, Change, GitHub};

use super::{Live, Server, lock, projection, session_event_notification_line, workspace};

#[derive(Serialize, Deserialize)]
struct Record {
    anchor: TurnId,
    call_id: ItemId,
    source: Change,
    pr: Option<PullRequestDetails>,
    #[serde(skip)]
    turn_id: Option<TurnId>,
}

impl Record {
    fn event(&self, live: &Live, epoch: SessionEpoch) -> Option<Event> {
        let activity = TurnPullRequest {
            turn_id: self.turn_id.clone()?,
            action: self.source.action(),
            pr: self.pr.clone()?,
        };
        Some(Event {
            thread_id: live.thread_id.clone(),
            submission_id: None,
            epoch,
            event: EventKind::Extension {
                name: PULL_REQUEST_EVENT.into(),
                data: json!(activity),
            },
        })
    }
}

type Resolution = (
    Change,
    Result<Option<PullRequestDetails>, GitHubUnavailable>,
);

pub(super) struct Tracker<'a> {
    server: &'a Arc<Server>,
    live: &'a Live,
    records: Vec<Record>,
    queries: FuturesOrdered<BoxFuture<'static, Resolution>>,
}

impl<'a> Tracker<'a> {
    pub(super) fn new(server: &'a Arc<Server>, live: &'a Live) -> Self {
        Self {
            server,
            live,
            records: Vec::new(),
            queries: FuturesOrdered::new(),
        }
    }

    pub(super) async fn observe(&mut self, event: &EventKind) {
        match event {
            EventKind::ThreadStarted { thread, .. } => self.restore(thread).await,
            EventKind::TurnCompleted { turn } => self.add_turn(turn).await,
            _ => {}
        }
    }

    async fn restore(&mut self, thread: &Thread) {
        self.queries.clear();
        self.records.clear();
        if !thread.turns.is_empty() {
            let path = self.live.path.clone();
            self.records = tokio::task::spawn_blocking(move || {
                let data = tiechui_session::meta(&path).ok()?.github?;
                serde_json::from_value(data).ok()
            })
            .await
            .ok()
            .flatten()
            .unwrap_or_default();
        }
        for record in &mut self.records {
            let Some(turn) = thread.turns.iter().find(|turn| turn.id == record.anchor) else {
                continue;
            };
            if changes(turn)
                .into_iter()
                .any(|(id, source)| id == record.call_id && source == record.source)
            {
                record.turn_id = Some(turn.id.clone());
            }
        }
        lock(&self.live.projection).github = self.events(thread.epoch);
        self.schedule(0);
    }

    async fn add_turn(&mut self, turn: &Turn) {
        let native = self.live.runtime == tiechui_protocol::DEFAULT_RUNTIME;
        if native && turn.model.is_none() {
            return;
        }
        let start = self.records.len();
        for (call_id, source) in changes(turn) {
            if self
                .records
                .iter()
                .any(|r| r.turn_id.is_some() && r.source == source)
            {
                continue;
            }
            let anchor = match turn.items.first() {
                Some(Item::Known(KnownItem::UserMessage { id, .. })) if native => {
                    TurnId(id.0.clone())
                }
                _ => turn.id.clone(),
            };
            self.records.push(Record {
                anchor,
                call_id,
                source,
                pr: None,
                turn_id: Some(turn.id.clone()),
            });
        }
        if self.records.len() > start {
            self.save().await;
            self.schedule(start);
        }
    }

    fn schedule(&mut self, start: usize) {
        for record in &self.records[start..] {
            if record.turn_id.is_none() || record.pr.is_some() {
                continue;
            }
            let source = record.source.clone();
            let home = self.server.home.clone();
            let cwd = self.live.cwd.clone();
            self.queries.push_back(
                async move {
                    let env = tokio::task::spawn_blocking(move || workspace::git_env(&home))
                        .await
                        .unwrap_or_default();
                    let result = GitHub::new(cwd, env).resolve(&source).await;
                    (source, result)
                }
                .boxed(),
            );
        }
    }

    pub(super) async fn next(&mut self) -> Resolution {
        match self.queries.next().await {
            Some(query) => query,
            None => std::future::pending().await,
        }
    }

    pub(super) async fn received(&mut self, (source, result): Resolution) {
        let Ok(pr) = result else { return };
        let Some(index) = self
            .records
            .iter()
            .position(|r| r.turn_id.is_some() && r.source == source)
        else {
            return;
        };
        let Some(pr) = pr else {
            self.records.remove(index);
            self.save().await;
            return;
        };
        self.records[index].pr = Some(pr);
        self.save().await;
        let dropped = {
            let mut proj = lock(&self.live.projection);
            let Some(event) = self.records[index].event(self.live, proj.epoch()) else {
                return;
            };
            proj.github.push(event.clone());
            let (seq, json) = proj.record_event(&event, Instant::now());
            self.server
                .enqueue_broadcast(&session_event_notification_line(seq, &json))
        };
        self.server.remove_clients(dropped);
        self.live.applied.notify_waiters();
    }

    fn events(&self, epoch: SessionEpoch) -> Vec<Event> {
        self.records
            .iter()
            .filter_map(|record| record.event(self.live, epoch))
            .collect()
    }

    async fn save(&mut self) {
        let path = self.live.path.clone();
        let records = json!(self.records);
        let saved = tokio::task::spawn_blocking(move || {
            tiechui_session::update_meta(&path, |meta| meta.github = Some(records))
        })
        .await;
        if !matches!(saved, Ok(Ok(()))) {
            eprintln!("chui app-server: could not save GitHub activity");
        }
    }
}

fn changes(turn: &Turn) -> Vec<(ItemId, Change)> {
    let mut calls = HashMap::new();
    let mut changes = Vec::new();
    for item in &turn.items {
        match item {
            Item::Known(KnownItem::ToolCall {
                id,
                name,
                arguments,
            }) if name == "bash" => {
                if let Some(script) = arguments["command"].as_str()
                    && (script.contains("create") || script.contains("push"))
                {
                    calls.insert(id, script);
                }
            }
            Item::Known(KnownItem::ToolResult {
                call_id,
                output,
                is_error: false,
                deferred: false,
                ..
            }) => {
                let Some(script) = calls.remove(call_id) else {
                    continue;
                };
                if output["structured_content"]["background"] == true
                    || output["structured_content"]["exit_code"]
                        .as_i64()
                        .is_some_and(|code| code != 0)
                {
                    continue;
                }
                let text = projection::extract_tool_output_text(output);
                for source in github::changes(script, &text) {
                    changes.push((call_id.clone(), source));
                }
            }
            _ => {}
        }
    }
    changes
}
