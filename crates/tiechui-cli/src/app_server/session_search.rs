use std::borrow::Cow;
use std::cmp::Reverse;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde_json::Value;
use tiechui_protocol::rpc::{self, Id};
use tiechui_protocol::{
    InputContent, Item, KnownItem, MessageId, SessionSearchHit, SessionSearchParams,
    SessionSearchResult, SessionSearchRole, ThreadId, Turn, TurnId,
};
use tiechui_session::{
    CandidateFile, SearchQuery, SearchScope, SessionStore, Summary, collect_candidate_files,
    strip_leading_pasted_attachments, summary_without_text,
};
use tokio_util::sync::CancellationToken;

use super::textgen::{cancelled_error, run_cancellable};
use super::{Reply, Server, internal, lock, parse, value};

pub(super) async fn search(
    server: &Arc<Server>,
    client_id: u64,
    rpc_id: &Id,
    params: Value,
) -> Reply {
    let params: SessionSearchParams = parse(params)?;
    let request_id = params.request_id.clone();
    let home = server.home.clone();
    let live_cwds: Vec<PathBuf> = lock(&server.sessions)
        .values()
        .filter(|live| !live.shutdown.is_cancelled())
        .map(|live| live.cwd.clone())
        .collect();
    run_cancellable(
        server,
        client_id,
        rpc_id,
        request_id.as_deref(),
        |cancel| async move {
            let Some(query) = SearchQuery::new(&params.query) else {
                return value(SessionSearchResult {
                    hits: Vec::new(),
                    more: false,
                });
            };
            let result = tokio::task::spawn_blocking(move || {
                search_blocking(
                    &home,
                    &query,
                    &params.cwds,
                    params.limit,
                    &live_cwds,
                    &cancel,
                )
            })
            .await
            .map_err(internal)??;
            value(result)
        },
    )
    .await
}

fn expand_scope(home: &Path, root: &str, live_cwds: &[PathBuf]) -> SearchScope {
    let path = Path::new(root);
    #[cfg(feature = "workspace")]
    if let Some(bot) = tiechui_workspace::bot_for_cwd(home, path) {
        return SearchScope {
            root: root.to_owned(),
            cwds: super::bots::bot_session_cwds(&bot.path, live_cwds),
            is_bot: true,
        };
    }
    #[cfg(not(feature = "workspace"))]
    let _ = live_cwds;
    SearchScope {
        root: root.to_owned(),
        cwds: super::project_session_cwds(home, path),
        is_bot: false,
    }
}

fn map_session_err(cancel: &CancellationToken, err: tiechui_session::SessionError) -> rpc::Error {
    if cancel.is_cancelled() {
        cancelled_error()
    } else {
        internal(err)
    }
}

fn check_cancel(cancel: &CancellationToken) -> Result<(), rpc::Error> {
    if cancel.is_cancelled() {
        Err(cancelled_error())
    } else {
        Ok(())
    }
}

fn skip_unreadable<T, E>(
    result: Result<T, E>,
    cancel: &CancellationToken,
) -> Result<Option<T>, rpc::Error> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(_) => {
            check_cancel(cancel)?;
            Ok(None)
        }
    }
}

fn search_blocking(
    home: &Path,
    query: &SearchQuery,
    cwds: &[String],
    limit: u32,
    live_cwds: &[PathBuf],
    cancel: &CancellationToken,
) -> Result<SessionSearchResult, rpc::Error> {
    let scopes: Vec<SearchScope> = cwds
        .iter()
        .map(|root| expand_scope(home, root, live_cwds))
        .collect();
    let candidates =
        collect_candidate_files(home, &scopes, cancel).map_err(|e| map_session_err(cancel, e))?;
    let max_hits = limit as usize;
    let mut hits = collect_hits(home, &candidates, query, max_hits, cancel)?;
    check_cancel(cancel)?;
    let more = hits.len() > max_hits;
    hits.sort_by(|a, b| {
        Reverse(a.modified)
            .cmp(&Reverse(b.modified))
            .then_with(|| a.thread_id.0.cmp(&b.thread_id.0))
    });
    hits.truncate(max_hits);
    Ok(SessionSearchResult { hits, more })
}

fn collect_hits(
    home: &Path,
    candidates: &[CandidateFile],
    query: &SearchQuery,
    max_hits: usize,
    cancel: &CancellationToken,
) -> Result<Vec<SessionSearchHit>, rpc::Error> {
    let mut raw_buf = Vec::new();
    let mut hits = Vec::new();
    for cand in candidates {
        check_cancel(cancel)?;
        let may_match = query
            .file_may_match(&cand.path, &mut raw_buf, cancel)
            .map_err(|e| map_session_err(cancel, e))?;
        if !may_match {
            continue;
        }
        if let Some(hit) = match_candidate_file(home, cand, query, cancel)? {
            hits.push(hit);
            if hits.len() > max_hits {
                break;
            }
        }
    }
    Ok(hits)
}

fn match_candidate_file(
    home: &Path,
    cand: &CandidateFile,
    query: &SearchQuery,
    cancel: &CancellationToken,
) -> Result<Option<SessionSearchHit>, rpc::Error> {
    let Some(store) = skip_unreadable(SessionStore::open_read_only(&cand.path, cancel), cancel)?
    else {
        return Ok(None);
    };
    if !cand.is_bot && !super::is_non_bot_session_cwd(home, &store.header().cwd) {
        return Ok(None);
    }
    let turns = tiechui_runtime::turns(&store);
    let Some((count, matched)) = find_latest_match(&turns, query) else {
        return Ok(None);
    };
    let Some(summary) =
        skip_unreadable(summary_without_text(&cand.path, cancel), cancel)?.flatten()
    else {
        return Ok(None);
    };
    Ok(Some(build_hit(cand, summary, count, matched, query)))
}

fn build_hit(
    cand: &CandidateFile,
    summary: Summary,
    count: u32,
    matched: MatchedMessage,
    query: &SearchQuery,
) -> SessionSearchHit {
    let (snippet, ranges) = query.snippet(&matched.text);
    SessionSearchHit {
        root: cand.root.clone(),
        thread_id: ThreadId(summary.header.id),
        path: summary.path.display().to_string(),
        cwd: summary.header.cwd.display().to_string(),
        title: summary.meta.title,
        first_message: summary.first_message,
        modified: summary.modified,
        archived_at: summary.meta.archived_at,
        role: matched.role,
        turn_id: matched.turn_id,
        message_id: matched.message_id,
        count,
        snippet,
        ranges,
    }
}

struct MatchedMessage {
    role: SessionSearchRole,
    turn_id: TurnId,
    message_id: Option<MessageId>,
    text: String,
}

fn find_latest_match(turns: &[Turn], query: &SearchQuery) -> Option<(u32, MatchedMessage)> {
    let mut count: u32 = 0;
    let mut latest = None;
    for turn in turns {
        scan_turn_matches(turn, query, &mut count, &mut latest);
    }
    latest.map(|matched| (count, matched))
}

fn scan_turn_matches(
    turn: &Turn,
    query: &SearchQuery,
    count: &mut u32,
    latest: &mut Option<MatchedMessage>,
) {
    let mut last_user_message_id: Option<MessageId> = None;
    for item in &turn.items {
        let Item::Known(known) = item else {
            continue;
        };
        let candidate = match known {
            KnownItem::UserMessage {
                content,
                message_id,
                ..
            } => {
                last_user_message_id = message_id.clone();
                Some((SessionSearchRole::User, user_message_text(content)))
            }
            KnownItem::AssistantMessage { text, .. } => {
                Some((SessionSearchRole::Assistant, Cow::Borrowed(text.as_str())))
            }
            _ => None,
        };
        if let Some((role, text)) = candidate
            && !text.is_empty()
            && query.matches(&text)
        {
            *count = count.saturating_add(1);
            *latest = Some(MatchedMessage {
                role,
                turn_id: turn.id.clone(),
                message_id: last_user_message_id.clone(),
                text: text.into_owned(),
            });
        }
    }
}

fn user_message_text(content: &[InputContent]) -> Cow<'_, str> {
    let mut parts = content.iter().filter_map(|block| match block {
        InputContent::Text { text } if !text.is_empty() => Some(text.as_str()),
        _ => None,
    });
    let Some(first) = parts.next() else {
        return Cow::Borrowed("");
    };
    let Some(second) = parts.next() else {
        return Cow::Borrowed(strip_leading_pasted_attachments(first));
    };
    let sep = if first.starts_with("<pasted-text") {
        "\n\n"
    } else {
        "\n"
    };
    let mut joined = String::with_capacity(first.len() + sep.len() + second.len());
    joined.push_str(first);
    joined.push_str(sep);
    joined.push_str(second);
    for part in parts {
        joined.push_str(sep);
        joined.push_str(part);
    }
    let stripped = strip_leading_pasted_attachments(&joined);
    if stripped.len() == joined.len() {
        Cow::Owned(joined)
    } else {
        Cow::Owned(stripped.to_owned())
    }
}
