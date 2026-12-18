use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use futures::{
    FutureExt, StreamExt,
    future::BoxFuture,
    stream::{FuturesOrdered, FuturesUnordered},
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use tiechui_protocol::workspace::{
    CI_RESULT_EVENT, GitHubUnavailable, PULL_REQUEST_EVENT, PullRequestDetails, PullRequestInfo,
    TurnPullRequest,
};
use tiechui_protocol::{
    Event, EventKind, Item, ItemId, KnownItem, SessionEpoch, Thread, Turn, TurnId,
};
use tiechui_workspace::github::{self, Change, CompletedRun, GitHub, Head, RunBatch};
use tokio::time;

use super::{Live, Server, lock, projection, session_event_notification_line, workspace};

#[cfg(all(test, unix))]
#[allow(clippy::unwrap_used)]
mod tests;

const CI_IDLE_LIMIT: Duration = Duration::from_secs(60 * 60);

#[derive(Default)]
enum Polling {
    #[default]
    Active,
    IdleSince(time::Instant),
    Stopped,
}

#[derive(Serialize, Deserialize)]
struct Record {
    anchor: Option<TurnId>,
    call_id: ItemId,
    source: Change,
    pr: Option<PullRequestDetails>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    results: Vec<CompletedRun>,
    #[serde(skip)]
    turn_id: Option<TurnId>,
    #[serde(skip)]
    polling: Polling,
}

impl Record {
    fn has_evidence(&self, evidence: &[(ItemId, Change)]) -> bool {
        evidence
            .iter()
            .any(|(id, source)| id == &self.call_id && source == &self.source)
    }

    fn recover_anchor(&self, thread: &Thread) -> Option<TurnId> {
        let mut matches = thread.turns.iter().filter(|turn| {
            turn.items.iter().any(|item| {
                matches!(item, Item::Known(KnownItem::ToolCall { id, .. }) if id == &self.call_id)
            }) && self.has_evidence(&changes(turn))
        });
        let turn = matches.next()?;
        matches.next().is_none().then(|| turn.id.clone())
    }

    fn restore(&mut self, turn: &Turn, evidence: &[(ItemId, Change)]) {
        if !self.has_evidence(evidence) {
            return;
        }
        if let Some(pr) = self.pr.take() {
            self.pr = self.source.verified_details(pr);
            if self.pr.is_none() {
                self.results.clear();
            }
        }
        self.turn_id = Some(turn.id.clone());
    }

    fn head(&self) -> Option<Head> {
        self.turn_id.as_ref()?;
        Head::of(self.pr.as_ref()?)
    }

    fn ci_event(
        &self,
        head: &Head,
        run: &CompletedRun,
        live: &Live,
        epoch: SessionEpoch,
    ) -> Option<Event> {
        let data = head.result(self.turn_id.clone()?, run);
        Some(extension(live, epoch, CI_RESULT_EVENT, data))
    }

    fn event(&self, live: &Live, epoch: SessionEpoch) -> Option<Event> {
        let activity = TurnPullRequest {
            turn_id: self.turn_id.clone()?,
            action: self.source.action(),
            pr: self.pr.clone()?,
        };
        Some(extension(live, epoch, PULL_REQUEST_EVENT, activity))
    }
}

fn extension(live: &Live, epoch: SessionEpoch, name: &str, data: impl Serialize) -> Event {
    Event {
        thread_id: live.thread_id.clone(),
        submission_id: None,
        epoch,
        event: EventKind::Extension {
            name: name.into(),
            data: json!(data),
        },
    }
}

pub(super) enum Update {
    PullRequest(
        Change,
        Duration,
        Result<Option<PullRequestDetails>, GitHubUnavailable>,
    ),
    Runs(Head, Duration, Result<RunBatch, GitHubUnavailable>),
}

pub(super) struct Tracker<'a> {
    server: &'a Arc<Server>,
    live: &'a Live,
    records: Vec<Record>,
    queries: FuturesOrdered<BoxFuture<'static, Update>>,
    polls: FuturesUnordered<BoxFuture<'static, Update>>,
}

impl<'a> Tracker<'a> {
    pub(super) fn new(server: &'a Arc<Server>, live: &'a Live) -> Self {
        Self {
            server,
            live,
            records: Vec::new(),
            queries: FuturesOrdered::new(),
            polls: FuturesUnordered::new(),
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
        self.polls.clear();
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
        self.restore_records(thread);
        lock(&self.live.projection).github = self.events(thread.epoch);
        self.schedule(0);
    }

    fn restore_records(&mut self, thread: &Thread) {
        let mut by_turn = HashMap::new();
        for record in &mut self.records {
            if record.anchor.is_none() {
                record.anchor = record.recover_anchor(thread);
            }
            if let Some(anchor) = record.anchor.clone() {
                by_turn.entry(anchor).or_insert_with(Vec::new).push(record);
            }
        }
        for turn in &thread.turns {
            let Some(records) = by_turn.remove(&turn.id) else {
                continue;
            };
            let evidence = changes(turn);
            for record in records {
                record.restore(turn, &evidence);
            }
        }
    }

    async fn add_turn(&mut self, turn: &Turn) {
        let native = self.live.runtime == tiechui_protocol::DEFAULT_RUNTIME;
        if native && turn.model.is_none() {
            return;
        }
        let start = self.records.len();
        for (call_id, source) in changes(turn) {
            if let Some(index) = self
                .records
                .iter()
                .position(|r| r.turn_id.is_some() && r.source == source)
            {
                if self.records[index].turn_id.as_ref() != Some(&turn.id) {
                    self.resume_pr(index);
                }
                continue;
            }
            let anchor = match (native, turn.items.first()) {
                (false, _) => Some(turn.id.clone()),
                (true, Some(Item::Known(KnownItem::UserMessage { id, .. }))) => {
                    Some(TurnId(id.0.clone()))
                }
                (true, _) => None,
            };
            self.records.push(Record {
                anchor,
                call_id,
                source,
                pr: None,
                results: Vec::new(),
                turn_id: Some(turn.id.clone()),
                polling: Polling::Active,
            });
        }
        if self.records.len() > start {
            self.save().await;
            self.schedule(start);
        }
    }

    fn schedule(&mut self, start: usize) {
        for (index, record) in self.records.iter().enumerate().skip(start) {
            if record.turn_id.is_none() {
                continue;
            }
            if let Some(head) = record.head() {
                if self.owner(&head) == Some(index) {
                    self.poll(index, head, Duration::ZERO);
                }
            } else {
                self.queries
                    .push_back(self.lookup(record.source.clone(), Duration::ZERO));
            }
        }
    }

    fn github(&self, delay: Duration) -> impl Future<Output = GitHub> + Send + 'static {
        let home = self.server.home.clone();
        let cwd = self.live.cwd.clone();
        async move {
            if !delay.is_zero() {
                tokio::time::sleep(delay).await;
            }
            let env = tokio::task::spawn_blocking(move || workspace::git_env(&home))
                .await
                .unwrap_or_default();
            GitHub::new(cwd, env)
        }
    }

    fn lookup(&self, source: Change, delay: Duration) -> BoxFuture<'static, Update> {
        let github = self.github(delay);
        async move {
            let result = github.await.resolve(&source).await;
            Update::PullRequest(source, delay, result)
        }
        .boxed()
    }

    fn owner(&self, head: &Head) -> Option<usize> {
        self.records
            .iter()
            .enumerate()
            .filter(|(_, record)| {
                record.turn_id.is_some()
                    && record.pr.as_ref().is_some_and(|pr| head.same_commit(pr))
            })
            .min_by_key(|(_, record)| record.results.is_empty())
            .map(|(index, _)| index)
    }

    fn poll(&self, index: usize, head: Head, delay: Duration) {
        let known = self.records[index].results.clone();
        let github = self.github(delay);
        self.polls.push(
            async move {
                let runs = github.await.runs(&head, &known).await;
                Update::Runs(head, delay, runs)
            }
            .boxed(),
        );
    }

    fn resume_pr(&mut self, index: usize) {
        for i in 0..self.records.len() {
            let record = &self.records[i];
            if matches!(record.polling, Polling::Stopped)
                && let (Some(pr), Some(other)) = (&self.records[index].pr, &record.pr)
                && pr.repo == other.repo
                && pr.number == other.number
                && let Some(head) = record.head()
            {
                self.records[i].polling = Polling::Active;
                self.poll(i, head, Duration::ZERO);
            }
        }
    }

    pub(super) async fn next(&mut self) -> Update {
        tokio::select! {
            Some(update) = self.queries.next() => update,
            Some(update) = self.polls.next() => update,
            else => std::future::pending().await,
        }
    }

    pub(super) async fn received(&mut self, update: Update) {
        match update {
            Update::PullRequest(source, delay, result) => {
                self.resolved(source, delay, result).await
            }
            Update::Runs(head, delay, result) => self.completed(head, delay, result).await,
        }
    }

    async fn completed(
        &mut self,
        head: Head,
        delay: Duration,
        result: Result<RunBatch, GitHubUnavailable>,
    ) {
        let Some(index) = self.owner(&head) else {
            return;
        };
        let record = &mut self.records[index];
        let batch = match result {
            Ok(batch) => batch,
            Err(reason) => {
                record.polling = Polling::Active;
                self.poll(index, head, retry_after(delay, reason));
                return;
            }
        };
        let mut next = poll_after(delay, &batch);
        let saved = &mut record.results;
        let start = saved.len();
        let mut seen: HashSet<_> = saved.iter().map(|run| (run.id, run.attempt)).collect();
        saved.extend(
            batch
                .completed
                .into_iter()
                .filter(|run| seen.insert((run.id, run.attempt))),
        );
        let changed = saved.len() != start;
        if batch.pending || batch.retry.is_some() {
            record.polling = Polling::Active;
        } else if let Polling::IdleSince(since) = record.polling
            && !changed
        {
            let remaining = CI_IDLE_LIMIT.saturating_sub(since.elapsed());
            if remaining.is_zero() {
                record.polling = Polling::Stopped;
                return;
            }
            next = next.min(remaining);
        } else {
            record.polling = Polling::IdleSince(time::Instant::now());
        }
        self.poll(index, head.clone(), next);
        if !changed {
            return;
        }
        self.save().await;
        let record = &self.records[index];
        let epoch = lock(&self.live.projection).epoch();
        for run in &record.results[start..] {
            if let Some(event) = record.ci_event(&head, run, self.live, epoch) {
                self.publish(event);
            }
        }
    }

    async fn resolved(
        &mut self,
        source: Change,
        delay: Duration,
        result: Result<Option<PullRequestDetails>, GitHubUnavailable>,
    ) {
        let pr = match result {
            Err(reason) => {
                self.polls
                    .push(self.lookup(source, retry_after(delay, reason)));
                return;
            }
            Ok(pr) => pr,
        };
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
        if let PullRequestInfo::Unavailable { reason } = pr.info {
            self.polls
                .push(self.lookup(source, retry_after(delay, reason)));
        }
        if self.records[index].pr.as_ref() == Some(&pr) {
            return;
        }
        let untracked = Head::of(&pr).filter(|head| self.owner(head).is_none());
        self.records[index].pr = Some(pr);
        self.save().await;
        let epoch = lock(&self.live.projection).epoch();
        if let Some(event) = self.records[index].event(self.live, epoch) {
            self.publish(event);
        }
        self.resume_pr(index);
        if let Some(head) = untracked {
            self.poll(index, head, Duration::ZERO);
        }
    }

    fn publish(&self, event: Event) {
        let dropped = {
            let mut proj = lock(&self.live.projection);
            if matches!(&event.event, EventKind::Extension { name, .. } if name == PULL_REQUEST_EVENT)
            {
                proj.github = self.events(proj.epoch());
            } else {
                proj.github.push(event.clone());
            }
            let (seq, json) = proj.record_event(&event, Instant::now());
            self.server
                .enqueue_broadcast(&session_event_notification_line(seq, &json))
        };
        self.server.remove_clients(dropped);
        self.live.applied.notify_waiters();
    }

    fn events(&self, epoch: SessionEpoch) -> Vec<Event> {
        let mut events = Vec::new();
        for record in &self.records {
            events.extend(record.event(self.live, epoch));
            if let Some(head) = record.head() {
                events.extend(
                    record
                        .results
                        .iter()
                        .filter_map(|run| record.ci_event(&head, run, self.live, epoch)),
                );
            }
        }
        events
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

fn poll_after(previous: Duration, batch: &RunBatch) -> Duration {
    let (min, max) = if let Some(reason) = batch.retry {
        return retry_after(previous, reason);
    } else if batch.pending {
        (1, 30)
    } else if batch.completed.is_empty() {
        (2, 300)
    } else {
        (30, 300)
    };
    (previous * 2).clamp(Duration::from_secs(min), Duration::from_secs(max))
}

fn retry_after(previous: Duration, reason: GitHubUnavailable) -> Duration {
    let minimum = match reason {
        GitHubUnavailable::RateLimited => 60,
        GitHubUnavailable::GhMissing | GitHubUnavailable::NotLoggedIn => 120,
        _ => 1,
    };
    (previous * 2).clamp(Duration::from_secs(minimum), Duration::from_secs(300))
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
