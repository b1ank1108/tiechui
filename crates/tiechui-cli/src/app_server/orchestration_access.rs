use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use serde::Serialize;
use tiechui_core::SessionNotice;
use tiechui_protocol::{
    ApprovalDecision, ApprovalId, ApprovalRequest, BotAccessAction, BotAccessAnswer, BotAccessBot,
    BotAccessScope, EventKind, NotificationItem, NotificationOutcome, NotificationSource, ThreadId,
    rpc,
};
use tiechui_runtime::PermissionRank;

use super::orchestration::{KnownProject, paths_same, to_compact_json};
use super::orchestration_control::run_switch_with_access;
use super::orchestration_dispatch::{
    ControlAccess, ControlAction, StartAccess, run_send_with_access, run_start_with_access,
};
use super::orchestration_notices::{NoticeRequester, SessionHold, check_target, deliver_notice};
use super::projection::Projection;
use super::{Server, invalid, lock};
use crate::session_tools::{SessionCaller, SessionStartParams};

const ACCESS_CARD_PREFIX: &str = "bot-access-";
const WAITING_NOTE: &str = "Waiting for user authorization; end your turn without calling this tool again, and the result will arrive as a notification.";
const DEFAULT_DENY_REASON: &str = "User declined access.";

#[derive(Serialize)]
pub(super) struct WaitingForUserResult {
    pub(super) status: &'static str,
    pub(super) project: String,
    pub(super) note: &'static str,
}

impl WaitingForUserResult {
    pub(super) fn new(project: String) -> Self {
        Self {
            status: "waiting_for_user",
            project,
            note: WAITING_NOTE,
        }
    }
}

pub(super) enum AccessOutcome<T> {
    Done(T, PathBuf),
    Waiting(WaitingForUserResult),
}

impl<T: Serialize> AccessOutcome<T> {
    pub(super) fn into_tool_json(self) -> Result<String, String> {
        match self {
            Self::Done(res, _) => to_compact_json(&res),
            Self::Waiting(waiting) => to_compact_json(&waiting),
        }
    }

    fn into_card_result(self) -> Result<(String, PathBuf), String> {
        match self {
            Self::Done(res, cwd) => Ok((to_compact_json(&res)?, cwd)),
            Self::Waiting(_) => Err("access is still missing after authorization".into()),
        }
    }
}

pub(super) fn modes_up_to(mode: &str) -> Vec<String> {
    match PermissionRank::parse(Some(mode)) {
        PermissionRank::Rules => vec!["rules".into()],
        PermissionRank::Auto => vec!["rules".into(), "auto".into()],
        PermissionRank::Yolo => vec!["rules".into(), "auto".into(), "yolo".into()],
    }
}

#[derive(Clone, PartialEq, Eq)]
pub(super) enum PendingAccessAction {
    Start(SessionStartParams),
    Control(ControlAction),
}

impl PendingAccessAction {
    fn kind(&self) -> BotAccessAction {
        match self {
            Self::Start(_) => BotAccessAction::Start,
            Self::Control(action) => action.kind(),
        }
    }

    fn tool_name(&self) -> &'static str {
        match self {
            Self::Start(_) => "session_start",
            Self::Control(action) => action.tool_name(),
        }
    }

    fn target_session_id(&self) -> Option<&str> {
        match self {
            Self::Start(_) => None,
            Self::Control(action) => Some(action.session_id()),
        }
    }
}

#[derive(Clone, Copy)]
enum GrantedScope<'a> {
    Project(&'a Path),
    Session(&'a str),
}

pub(super) struct BotAccessSpec {
    pub(super) bots: Vec<BotAccessBot>,
    pub(super) project: KnownProject,
    pub(super) caller: SessionCaller,
    pub(super) subject: String,
    pub(super) modes: Vec<String>,
    pub(super) action: PendingAccessAction,
}

impl BotAccessSpec {
    fn requester(&self) -> NoticeRequester {
        NoticeRequester {
            session_id: ThreadId(self.caller.session_id.clone()),
            bot_id: self.caller.bot_id().map(str::to_owned),
        }
    }

    fn to_request(&self) -> ApprovalRequest {
        ApprovalRequest::BotAccess {
            bots: self.bots.clone(),
            action: self.action.kind(),
            project: self.project.name.clone(),
            project_path: self.project.raw_path.clone(),
            subject: self.subject.clone(),
            modes: self.modes.clone(),
        }
    }
}

struct PendingAccessCard {
    approval_id: ApprovalId,
    thread_id: ThreadId,
    spec: BotAccessSpec,
}

enum ParsedDecision {
    Allow(Option<BotAccessAnswer>),
    Refuse(String),
}

#[derive(Default)]
pub(super) struct AccessRegistry {
    next_id: AtomicU64,
    cards: Mutex<HashMap<ThreadId, Vec<PendingAccessCard>>>,
}

impl AccessRegistry {
    pub(super) fn has_pending(&self, thread_id: &ThreadId) -> bool {
        lock(&self.cards)
            .get(thread_id)
            .is_some_and(|list| !list.is_empty())
    }

    fn contains(&self, thread_id: &ThreadId, approval_id: &ApprovalId) -> bool {
        lock(&self.cards)
            .get(thread_id)
            .is_some_and(|list| list.iter().any(|card| &card.approval_id == approval_id))
    }

    fn emit_card(
        &self,
        server: &Arc<Server>,
        thread_id: &ThreadId,
        projection: &Mutex<Projection>,
        approval_id: ApprovalId,
        request: ApprovalRequest,
    ) {
        let check_id = approval_id.clone();
        server.emit_synthetic_event_if(
            thread_id,
            projection,
            EventKind::ApprovalRequested {
                turn_id: None,
                approval_id,
                request,
            },
            |proj| {
                proj.pending_approval_turn(&check_id).is_none()
                    && self.contains(thread_id, &check_id)
            },
        );
    }

    pub(super) fn raise_or_join(
        &self,
        server: &Arc<Server>,
        thread_id: &ThreadId,
        spec: BotAccessSpec,
    ) -> Result<WaitingForUserResult, String> {
        if server.live(thread_id).is_err() {
            return Err(format!("session {} is not open", thread_id.0));
        }
        let project = spec.project.name.clone();
        let raised = {
            let mut map = lock(&self.cards);
            let list = map.entry(thread_id.clone()).or_default();
            if list.iter().any(|card| card.spec.action == spec.action) {
                None
            } else {
                let seq = self.next_id.fetch_add(1, Ordering::Relaxed) + 1;
                let approval_id = ApprovalId(format!("{ACCESS_CARD_PREFIX}{seq}"));
                let request = spec.to_request();
                list.push(PendingAccessCard {
                    approval_id: approval_id.clone(),
                    thread_id: thread_id.clone(),
                    spec,
                });
                Some((approval_id, request))
            }
        };
        if let Some((approval_id, request)) = raised {
            if let Ok(live) = server.live(thread_id) {
                self.emit_card(
                    server,
                    thread_id,
                    &live.projection,
                    approval_id.clone(),
                    request,
                );
                live.applied.notify_waiters();
            }
            if server.live(thread_id).is_err() {
                self.remove_one(thread_id, &approval_id);
            }
        }
        Ok(WaitingForUserResult::new(project))
    }

    fn remove_one(&self, thread_id: &ThreadId, approval_id: &ApprovalId) {
        let mut map = lock(&self.cards);
        if let Some(list) = map.get_mut(thread_id) {
            list.retain(|card| &card.approval_id != approval_id);
            if list.is_empty() {
                map.remove(thread_id);
            }
        }
    }

    pub(super) fn try_answer(
        &self,
        server: &Arc<Server>,
        thread_id: &ThreadId,
        approval_id: &ApprovalId,
        decision: &ApprovalDecision,
    ) -> Result<bool, rpc::Error> {
        let (card, parsed) = {
            let mut map = lock(&self.cards);
            let Some(list) = map.get_mut(thread_id) else {
                return Ok(false);
            };
            let Some(pos) = list.iter().position(|c| &c.approval_id == approval_id) else {
                return Ok(false);
            };
            let parsed = parse_access_decision(decision, &list[pos].spec.modes)?;
            let card = list.remove(pos);
            if list.is_empty() {
                map.remove(thread_id);
            }
            (card, parsed)
        };
        resolve_and_spawn(server, card, parsed);
        Ok(true)
    }

    pub(super) fn withdraw_session(
        &self,
        server: &Arc<Server>,
        thread_id: &ThreadId,
        projection: Option<&Mutex<Projection>>,
    ) {
        let removed = lock(&self.cards).remove(thread_id).unwrap_or_default();
        if removed.is_empty() {
            return;
        }
        let live = projection
            .is_none()
            .then(|| server.live(thread_id).ok())
            .flatten();
        let Some(proj) = projection.or_else(|| live.as_ref().map(|l| l.projection.as_ref())) else {
            return;
        };
        for card in removed {
            let event = EventKind::ApprovalResolved {
                approval_id: card.approval_id,
            };
            server.emit_synthetic_event_if(thread_id, proj, event, |_| true);
        }
        if let Some(live) = live {
            live.applied.notify_waiters();
            check_target(server, thread_id, &live, Some(NotificationOutcome::Stopped));
            server.orchestration.notices.recheck_origin(&live);
            server.try_close_idle_pending(thread_id, &live);
        }
    }

    pub(super) fn reemit_for_projection(
        &self,
        server: &Arc<Server>,
        thread_id: &ThreadId,
        projection: &Mutex<Projection>,
    ) {
        let pending: Vec<(ApprovalId, ApprovalRequest)> = lock(&self.cards)
            .get(thread_id)
            .map(|list| {
                list.iter()
                    .map(|card| (card.approval_id.clone(), card.spec.to_request()))
                    .collect()
            })
            .unwrap_or_default();
        for (approval_id, request) in pending {
            self.emit_card(server, thread_id, projection, approval_id, request);
        }
    }

    fn take_satisfied(
        &self,
        granted_bots: &[BotAccessBot],
        scope: GrantedScope<'_>,
        granted_rank: PermissionRank,
    ) -> Vec<PendingAccessCard> {
        let mut map = lock(&self.cards);
        let mut matched = Vec::new();
        for list in map.values_mut() {
            let mut idx = 0;
            while idx < list.len() {
                if card_satisfied_by(&list[idx].spec, granted_bots, scope, granted_rank) {
                    matched.push(list.remove(idx));
                } else {
                    idx += 1;
                }
            }
        }
        map.retain(|_, list| !list.is_empty());
        matched
    }
}

fn parse_access_decision(
    decision: &ApprovalDecision,
    modes: &[String],
) -> Result<ParsedDecision, rpc::Error> {
    match decision {
        ApprovalDecision::Accept {
            content: Some(value),
        } => {
            let answer: BotAccessAnswer = serde_json::from_value(value.clone())
                .map_err(|e| invalid(format!("invalid bot access answer: {e}")))?;
            if !modes.iter().any(|m| m == &answer.permission_mode) {
                return Err(invalid(format!(
                    "permission_mode '{}' is not allowed for this request",
                    answer.permission_mode
                )));
            }
            Ok(ParsedDecision::Allow(Some(answer)))
        }
        ApprovalDecision::Deny { reason } => {
            let text = reason
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(DEFAULT_DENY_REASON);
            Ok(ParsedDecision::Refuse(text.to_owned()))
        }
        ApprovalDecision::Decline | ApprovalDecision::Cancel => {
            Ok(ParsedDecision::Refuse(DEFAULT_DENY_REASON.to_owned()))
        }
        ApprovalDecision::Accept { content: None }
        | ApprovalDecision::AllowOnce
        | ApprovalDecision::AllowSession { .. } => {
            Err(invalid("invalid decision for bot access approval"))
        }
    }
}

fn card_satisfied_by(
    spec: &BotAccessSpec,
    granted_bots: &[BotAccessBot],
    scope: GrantedScope<'_>,
    granted_rank: PermissionRank,
) -> bool {
    let target_matches = match scope {
        GrantedScope::Project(project_key) => paths_same(&spec.project.key, project_key),
        GrantedScope::Session(session_id) => spec.action.target_session_id() == Some(session_id),
    };
    if !target_matches {
        return false;
    }
    let min_mode = spec.modes.first().map(String::as_str);
    if granted_rank < PermissionRank::parse(min_mode) {
        return false;
    }
    !spec.bots.is_empty()
        && spec
            .bots
            .iter()
            .all(|bot| granted_bots.iter().any(|g| g.id == bot.id))
}

fn resolve_and_spawn(server: &Arc<Server>, card: PendingAccessCard, decision: ParsedDecision) {
    let hold = SessionHold::acquire(server, &card.thread_id);
    server.emit_synthetic_event(
        &card.thread_id,
        EventKind::ApprovalResolved {
            approval_id: card.approval_id.clone(),
        },
    );
    let srv = Arc::clone(server);
    tokio::spawn(async move {
        finish_card(srv, card, decision, hold).await;
    });
}

fn continue_satisfied_cards(
    server: &Arc<Server>,
    granted_bots: &[BotAccessBot],
    scope: GrantedScope<'_>,
    granted_mode: &str,
) {
    let rank = PermissionRank::parse(Some(granted_mode));
    for card in server
        .orchestration
        .access
        .take_satisfied(granted_bots, scope, rank)
    {
        resolve_and_spawn(server, card, ParsedDecision::Allow(None));
    }
}

async fn store_card_grant(
    server: &Arc<Server>,
    card: &PendingAccessCard,
    answer: Option<BotAccessAnswer>,
) -> Result<StartAccess, String> {
    match answer {
        Some(BotAccessAnswer {
            scope: BotAccessScope::Once,
            permission_mode,
        }) => {
            if let Some(target_sid) = card.spec.action.target_session_id() {
                super::bot_grants::set_session_grants(
                    server,
                    &card.spec.bots,
                    target_sid,
                    &permission_mode,
                )
                .await?;
                continue_satisfied_cards(
                    server,
                    &card.spec.bots,
                    GrantedScope::Session(target_sid),
                    &permission_mode,
                );
                Ok(StartAccess::RequireGrant)
            } else {
                Ok(StartAccess::Once {
                    bots: card.spec.bots.clone(),
                    mode: permission_mode,
                })
            }
        }
        Some(BotAccessAnswer {
            scope: BotAccessScope::Project,
            permission_mode,
        }) => {
            super::bot_grants::set_project_grants(
                server,
                &card.spec.bots,
                &card.spec.project.path,
                &permission_mode,
            )
            .await?;
            continue_satisfied_cards(
                server,
                &card.spec.bots,
                GrantedScope::Project(&card.spec.project.key),
                &permission_mode,
            );
            Ok(StartAccess::RequireGrant)
        }
        None => Ok(StartAccess::RequireGrant),
    }
}

async fn run_allowed_card(
    server: &Arc<Server>,
    card: &PendingAccessCard,
    answer: Option<BotAccessAnswer>,
) -> Result<(String, PathBuf), String> {
    let start_access = store_card_grant(server, card, answer).await?;
    let caller_tid = ThreadId(card.spec.caller.session_id.clone());
    let caller_live = server.live(&caller_tid).map_err(|e| e.message)?;
    match &card.spec.action {
        PendingAccessAction::Start(params) => run_start_with_access(
            Arc::clone(server),
            card.spec.caller.clone(),
            caller_live,
            params.clone(),
            start_access,
        )
        .await?
        .into_card_result(),
        PendingAccessAction::Control(ControlAction::Send {
            session_id,
            message,
            interrupt,
        }) => run_send_with_access(
            Arc::clone(server),
            card.spec.caller.clone(),
            caller_live,
            session_id.clone(),
            message.clone(),
            *interrupt,
            ControlAccess::RequireGrant,
        )
        .await?
        .into_card_result(),
        PendingAccessAction::Control(ControlAction::SwitchRuntime(params)) => {
            run_switch_with_access(
                Arc::clone(server),
                card.spec.caller.clone(),
                caller_live,
                params.clone(),
                ControlAccess::RequireGrant,
            )
            .await?
            .into_card_result()
        }
    }
}

async fn finish_card(
    server: Arc<Server>,
    card: PendingAccessCard,
    decision: ParsedDecision,
    hold: Option<SessionHold>,
) {
    let ran = match decision {
        ParsedDecision::Refuse(reason) => Err((NotificationOutcome::Stopped, reason)),
        ParsedDecision::Allow(answer) => run_allowed_card(&server, &card, answer)
            .await
            .map_err(|err| (NotificationOutcome::Failed, err)),
    };
    let (outcome, detail_line, summary, target_cwd) = match ran {
        Ok((result_json, cwd)) => (
            NotificationOutcome::Completed,
            format!("result: {result_json}"),
            String::new(),
            cwd,
        ),
        Err((outcome, reason)) => (
            outcome,
            format!("reason: {reason}"),
            reason,
            card.spec.project.path.clone(),
        ),
    };
    let tool = card.spec.action.tool_name();
    let project = &card.spec.project.name;
    let status = match outcome {
        NotificationOutcome::Completed => "completed",
        NotificationOutcome::Stopped => "stopped",
        NotificationOutcome::Failed => "failed",
    };
    let notice = SessionNotice {
        text: format!(
            "Access request resolved.\ntool: {tool}\nproject: {project}\noutcome: {status}\n{detail_line}"
        ),
        item: NotificationItem {
            source: NotificationSource::Access,
            task_id: card.approval_id.0,
            name: Some(project.clone()),
            outcome,
            summary,
            detail: None,
            timestamp: tiechui_session::now_ms(),
        },
    };
    deliver_notice(server, target_cwd, card.spec.requester(), notice, hold).await;
}

#[cfg(test)]
#[path = "orchestration_access_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "orchestration_handoff_tests.rs"]
mod handoff_tests;
