//! Read-only views for choosing a session, as the resume picker reads them: summaries to
//! list and search, and the current branch as conversation parts. Files are opened
//! without the writer lock and never written.

use std::path::{Path, PathBuf};

use serde_json::Value;
use tiechui_model::{Content, Message, Role};
use tokio_util::sync::CancellationToken;

use crate::storage::{list_all, list_many};
use crate::{EntryKind, Header, Meta, SessionError, SessionList, SessionStore, check_cancel};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Summary {
    pub path: PathBuf,
    pub header: Header,
    /// Unix milliseconds of the latest user or assistant message.
    pub modified: u64,
    pub first_message: String,
    /// Every user and assistant text, for search.
    pub text: String,
    pub meta: Meta,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Part {
    User(String),
    Assistant(String),
    /// A tool the assistant called.
    Call {
        name: String,
        arguments: Value,
    },
    /// What a tool returned.
    Output(String),
    /// A compaction's summary of the messages it replaced.
    Compaction(String),
    Notice(String),
}

/// Sessions with a conversation in `cwd`'s directory or, given none, in every directory.
/// Files that cannot be read are diagnostics; cancellation is an error.
pub fn summaries(
    home: &Path,
    cwd: Option<&Path>,
    cancel: &CancellationToken,
) -> Result<(Vec<Summary>, Vec<SessionError>), SessionError> {
    let list = match cwd {
        Some(cwd) => crate::list(home, cwd, cancel)?,
        None => list_all(home, cancel)?,
    };
    summarize_list(home, list, cancel)
}

/// Sessions with a conversation across multiple working directories.
/// The first directory must exist; secondary directories (such as removed worktrees) are
/// resolved best-effort and deduplicated by canonical session directory.
pub fn summaries_in(
    home: &Path,
    cwds: &[PathBuf],
    cancel: &CancellationToken,
) -> Result<(Vec<Summary>, Vec<SessionError>), SessionError> {
    summarize_list(home, list_many(home, cwds, cancel)?, cancel)
}

fn summarize_list(
    home: &Path,
    list: SessionList,
    cancel: &CancellationToken,
) -> Result<(Vec<Summary>, Vec<SessionError>), SessionError> {
    let mut summaries = Vec::new();
    let mut diagnostics = list.diagnostics;
    for session in list.sessions {
        check_cancel(&session.path, cancel)?;
        match summary(&session.path, cancel) {
            Ok(Some(summary)) => summaries.push(summary),
            Ok(None) => {}
            Err(error) => diagnostics.push(error),
        }
    }
    check_cancel(home, cancel)?;
    Ok((summaries, diagnostics))
}

fn summary(path: &Path, cancel: &CancellationToken) -> Result<Option<Summary>, SessionError> {
    let store = SessionStore::open_read_only(path, cancel)?;
    let mut modified = None;
    let mut first_message = None;
    let mut texts = Vec::new();
    for entry in store.entries() {
        let EntryKind::Message { message, .. } = &entry.kind else {
            continue;
        };
        if !matches!(message.role, Role::User | Role::Assistant) {
            continue;
        }
        modified = modified.max(Some(entry.timestamp));
        let text = text(message);
        if text.is_empty() {
            continue;
        }
        if message.role == Role::User {
            first_message = first_message.or_else(|| first_message_text(message));
        }
        texts.push(text);
    }
    // Sessions that were opened and left are not worth resuming.
    let Some(modified) = modified else {
        return Ok(None);
    };
    Ok(Some(Summary {
        path: store.path().to_owned(),
        header: store.header().clone(),
        modified,
        first_message: first_message.unwrap_or_default(),
        text: texts.join(" "),
        meta: crate::meta(path)?,
    }))
}

fn text(message: &Message) -> String {
    message
        .content
        .iter()
        .filter_map(|content| match content {
            Content::Text { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn valid_pasted_tag(tag: &str) -> bool {
    match tag.strip_prefix("pasted-text") {
        Some("") => true,
        Some(rest) => rest
            .strip_prefix('-')
            .is_some_and(|digits| !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit())),
        None => false,
    }
}

fn parse_leading_pasted_envelope(input: &str) -> Option<(&str, &str)> {
    let after_lt = input.strip_prefix('<')?;
    let (tag, after_tag) = after_lt.split_once(" label=\"")?;
    if !valid_pasted_tag(tag) {
        return None;
    }
    let (label, after_open) = after_tag.split_once("\">\n")?;
    if label.contains('"') {
        return None;
    }
    let close = format!("\n</{tag}>");
    let end = after_open.find(&close)?;
    let inner = &after_open[..end];
    let after_close = &after_open[end + close.len()..];
    let rest = if after_close.is_empty() {
        ""
    } else {
        after_close.strip_prefix("\n\n")?
    };
    Some((inner, rest))
}

/// Strip leading `<pasted-text(-\d+)? label="...">...</pasted-text...>` envelopes when
/// computing summaries and title inputs, preferring body text or inner text without XML tags.
pub fn strip_pasted_text_envelopes(raw: &str) -> String {
    if !raw.starts_with("<pasted-text") {
        return raw.to_owned();
    }
    let mut rest = raw;
    let mut inners = Vec::new();
    while let Some((inner, next)) = parse_leading_pasted_envelope(rest) {
        inners.push(inner);
        rest = next;
    }
    if inners.is_empty() {
        return raw.to_owned();
    }
    let body = rest.trim();
    if !body.is_empty() {
        return body.to_owned();
    }
    inners
        .into_iter()
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .collect::<Vec<_>>()
        .join("\n\n")
}

fn first_message_text(message: &Message) -> Option<String> {
    let parts: Vec<&str> = message
        .content
        .iter()
        .filter_map(|content| match content {
            Content::Text { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    let candidate = if parts
        .first()
        .is_some_and(|first| first.starts_with("<pasted-text"))
    {
        strip_pasted_text_envelopes(&parts.join("\n\n"))
    } else {
        parts.join(" ")
    };
    (!candidate.is_empty()).then_some(candidate)
}

/// The current branch from the root, including messages a compaction replaced and the
/// compaction's summary. Thinking and provider data are not conversation.
pub fn preview(path: &Path, cancel: &CancellationToken) -> Result<Vec<Part>, SessionError> {
    let store = SessionStore::open_read_only(path, cancel)?;
    let leaf = store.current_leaf().unwrap_or(&store.header().id);
    let mut parts = Vec::new();
    for entry in store.path_to_root(leaf)? {
        match &entry.kind {
            EntryKind::Message { message, .. } => {
                let part = match message.role {
                    Role::System => continue,
                    Role::User => Part::User,
                    Role::Assistant => Part::Assistant,
                    Role::Tool => Part::Output,
                };
                let text = contents(&message.content);
                if !text.is_empty() {
                    parts.push(part(text));
                }
                parts.extend(message.content.iter().filter_map(|content| match content {
                    Content::ToolCall(call) => Some(Part::Call {
                        name: call.name.clone(),
                        arguments: call.arguments.clone(),
                    }),
                    _ => None,
                }));
            }
            EntryKind::Compaction { summary, .. } if !summary.is_empty() => {
                parts.push(Part::Compaction(summary.clone()));
            }
            EntryKind::CustomMessage {
                hidden: false,
                text,
                ..
            } if !text.is_empty() => parts.push(Part::Notice(text.clone())),
            _ => {}
        }
    }
    Ok(parts)
}

fn contents(parts: &[Content]) -> String {
    parts
        .iter()
        .filter_map(|content| match content {
            Content::Text { text, .. } => Some(text.clone()),
            Content::Image { mime_type, .. } => Some(format!("[image: {mime_type}; data omitted]")),
            Content::ToolResult(result) => {
                Some(contents(&result.content)).filter(|text| !text.is_empty())
            }
            Content::ToolCall(_) | Content::Thinking { .. } => None,
        })
        .collect::<Vec<_>>()
        .join("\n\n")
}
