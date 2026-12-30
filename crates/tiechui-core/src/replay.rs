//! History as the current model may read it: replay data
//! of other models is dropped, their tool call ids are normalized for the target wire, and
//! images become placeholders for models without vision.

use std::collections::{HashMap, HashSet};

use serde_json::json;
use tiechui_model::{Content, Message, OpaqueData, Role, StopReason, ToolResult};
use tiechui_session::ModelRef;

const USER_IMAGE: &str = "(image omitted: model does not support images)";
const TOOL_IMAGE: &str = "(tool image omitted: model does not support images)";

fn unique_call_id(base: String, used: &mut HashSet<String>) -> String {
    let base = if base.is_empty() {
        "call".to_owned()
    } else {
        base
    };
    if used.insert(base.clone()) {
        return base;
    }
    let mut suffix = 2u64;
    loop {
        let candidate = format!("{base}_{suffix}");
        if used.insert(candidate.clone()) {
            return candidate;
        }
        suffix += 1;
    }
}

fn prepare_same_model_assistant(
    message: &mut Message,
    ids: &mut HashMap<String, String>,
    used_ids: &mut HashSet<String>,
) {
    message.content.retain(|block| {
        !matches!(
            block,
            Content::Thinking { text, redacted: false, opaque: None } if text.trim().is_empty()
        )
    });
    for block in &mut message.content {
        if let Content::ToolCall(call) = block {
            let id = unique_call_id(call.id.clone(), used_ids);
            if id != call.id {
                ids.insert(std::mem::replace(&mut call.id, id.clone()), id);
            }
        }
    }
}

fn normalize_foreign_tool_call(
    mut call: tiechui_model::ToolCall,
    foreign_call_opaque: Option<&OpaqueData>,
    normalize: &impl Fn(&str) -> String,
    ids: &mut HashMap<String, String>,
    used_ids: &mut HashSet<String>,
) -> tiechui_model::ToolCall {
    call.opaque = foreign_call_opaque.cloned();
    if call.name.is_empty() {
        call.name = "tool".into();
    }
    if !call.arguments.is_object() {
        call.arguments = if call.arguments.is_null() {
            json!({})
        } else {
            json!({ "value": call.arguments })
        };
    }
    let normalized = normalize(&call.id);
    let id = unique_call_id(normalized, used_ids);
    if id != call.id {
        ids.insert(std::mem::replace(&mut call.id, id.clone()), id);
    }
    call
}

// Signatures and reasoning are valid only for the model that produced them,
// and readable thinking sent as text would read as part of the reply.
fn prepare_foreign_assistant(
    message: &mut Message,
    foreign_call_opaque: Option<&OpaqueData>,
    normalize: &impl Fn(&str) -> String,
    ids: &mut HashMap<String, String>,
    used_ids: &mut HashSet<String>,
) {
    message.opaque = None;
    message.content = std::mem::take(&mut message.content)
        .into_iter()
        .filter_map(|block| match block {
            Content::Thinking { .. } => None,
            Content::Text { text, .. } => Some(Content::Text { text, opaque: None }),
            Content::ToolCall(call) => Some(Content::ToolCall(normalize_foreign_tool_call(
                call,
                foreign_call_opaque,
                normalize,
                ids,
                used_ids,
            ))),
            block @ (Content::Image { .. } | Content::ToolResult(_)) => Some(block),
        })
        .collect();
}

fn prepare_tool_message(message: &mut Message, images: bool, ids: &HashMap<String, String>) {
    for block in &mut message.content {
        if let Content::ToolResult(result) = block {
            if let Some(id) = ids.get(&result.call_id) {
                result.call_id = id.clone();
            }
            if !images {
                result.content = placeholders(std::mem::take(&mut result.content), TOOL_IMAGE);
            }
        }
    }
}

pub fn prepare(
    history: Vec<(Message, Option<ModelRef>, Option<StopReason>)>,
    current: &ModelRef,
    images: bool,
    error_images: bool,
    foreign_call_opaque: Option<&OpaqueData>,
    normalize: impl Fn(&str) -> String,
) -> Vec<Message> {
    prepare_with_origins(
        history,
        current,
        images,
        error_images,
        foreign_call_opaque,
        normalize,
    )
    .into_iter()
    .map(|(message, _)| message)
    .collect()
}

pub fn prepare_with_origins(
    history: Vec<(Message, Option<ModelRef>, Option<StopReason>)>,
    current: &ModelRef,
    images: bool,
    error_images: bool,
    foreign_call_opaque: Option<&OpaqueData>,
    normalize: impl Fn(&str) -> String,
) -> Vec<(Message, Option<ModelRef>)> {
    let mut ids = HashMap::new();
    let mut used_ids = HashSet::new();
    let transformed = history.into_iter().map(|(mut message, origin, reason)| {
        match message.role {
            Role::Assistant if origin.as_ref() == Some(current) => {
                prepare_same_model_assistant(&mut message, &mut ids, &mut used_ids);
            }
            Role::Assistant => {
                prepare_foreign_assistant(
                    &mut message,
                    foreign_call_opaque,
                    &normalize,
                    &mut ids,
                    &mut used_ids,
                );
            }
            Role::User => {
                if !images {
                    message.content = placeholders(message.content, USER_IMAGE);
                }
            }
            Role::Tool => prepare_tool_message(&mut message, images, &ids),
            Role::System => {}
        }
        (message, origin, reason)
    });
    repair(transformed, error_images)
}

fn extract_error_tool_images(result: &mut ToolResult, name: &str, attachments: &mut Vec<Content>) {
    let images: Vec<_> = result
        .content
        .iter()
        .filter(|block| matches!(block, Content::Image { .. }))
        .cloned()
        .collect();
    if !images.is_empty() {
        attachments.push(Content::Text {
            text: format!(
                "Images from the error result of tool call {} ({name}):",
                result.call_id
            ),
            opaque: None,
        });
        attachments.extend(images);
        result.content = placeholders(
            std::mem::take(&mut result.content),
            "(image attached after the tool results)",
        );
    }
}

fn repair_tool_message(
    message: &mut Message,
    pending: &mut Vec<(String, String)>,
    attachments: &mut Vec<Content>,
    error_images: bool,
) {
    message.content.retain_mut(|block| {
        let Content::ToolResult(result) = block else {
            return false;
        };
        let Some(index) = pending.iter().position(|(id, _)| id == &result.call_id) else {
            return false;
        };
        let (_, name) = pending.remove(index);
        if !error_images && result.is_error {
            extract_error_tool_images(result, &name, attachments);
        }
        true
    });
}

fn repair_assistant_message(
    message: Message,
    origin: Option<ModelRef>,
    reason: Option<StopReason>,
    out: &mut Vec<(Message, Option<ModelRef>)>,
    pending: &mut Vec<(String, String)>,
) {
    if matches!(reason, Some(StopReason::Cancelled | StopReason::Error))
        || message.content.is_empty()
    {
        return;
    }
    pending.extend(message.content.iter().filter_map(|block| match block {
        Content::ToolCall(call) => Some((call.id.clone(), call.name.clone())),
        _ => None,
    }));
    out.push((message, origin));
}

/// Close each assistant's calls before another turn, retaining system messages in order.
fn repair(
    history: impl Iterator<Item = (Message, Option<ModelRef>, Option<StopReason>)>,
    error_images: bool,
) -> Vec<(Message, Option<ModelRef>)> {
    let mut out = Vec::new();
    let mut pending = Vec::new();
    let mut held = Vec::new();
    let mut attachments = Vec::new();
    for (mut message, origin, reason) in history {
        match message.role {
            Role::Assistant => {
                close(&mut out, &mut pending, &mut attachments, &mut held);
                repair_assistant_message(message, origin, reason, &mut out, &mut pending);
            }
            Role::User => {
                close(&mut out, &mut pending, &mut attachments, &mut held);
                out.push((message, origin));
            }
            Role::System => {
                if pending.is_empty() {
                    close(&mut out, &mut pending, &mut attachments, &mut held);
                    out.push((message, origin));
                } else {
                    held.push((message, origin));
                }
            }
            Role::Tool => {
                repair_tool_message(&mut message, &mut pending, &mut attachments, error_images);
                if !message.content.is_empty() {
                    out.push((message, origin));
                }
            }
        }
    }
    close(&mut out, &mut pending, &mut attachments, &mut held);
    out
}

fn close(
    out: &mut Vec<(Message, Option<ModelRef>)>,
    pending: &mut Vec<(String, String)>,
    attachments: &mut Vec<Content>,
    held: &mut Vec<(Message, Option<ModelRef>)>,
) {
    for (call_id, _) in pending.drain(..) {
        out.push((
            Message {
                role: Role::Tool,
                content: vec![Content::ToolResult(ToolResult {
                    call_id,
                    is_error: true,
                    content: vec![Content::Text {
                        text: "No result provided".into(),
                        opaque: None,
                    }],
                })],
                opaque: None,
            },
            None,
        ));
    }
    if !attachments.is_empty() {
        out.push((
            Message {
                role: Role::User,
                content: std::mem::take(attachments),
                opaque: None,
            },
            None,
        ));
    }
    out.append(held);
}

/// One placeholder per run of images.
fn placeholders(content: Vec<Content>, placeholder: &str) -> Vec<Content> {
    let mut out: Vec<Content> = Vec::with_capacity(content.len());
    for block in content {
        if !matches!(block, Content::Image { .. }) {
            out.push(block);
        } else if !matches!(out.last(), Some(Content::Text { text, .. }) if text == placeholder) {
            out.push(Content::Text {
                text: placeholder.into(),
                opaque: None,
            });
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use tiechui_model::{ModelId, OpaqueData, ToolCall};

    use super::*;

    fn model(provider: &str) -> ModelRef {
        ModelRef {
            provider: provider.into(),
            model: ModelId(format!("{provider}/m")),
        }
    }

    fn text(text: &str) -> Content {
        Content::Text {
            text: text.into(),
            opaque: None,
        }
    }

    fn image() -> Content {
        Content::Image {
            mime_type: "image/png".into(),
            data: "AA==".into(),
        }
    }

    fn message(role: Role, content: Vec<Content>) -> Message {
        Message {
            role,
            content,
            opaque: None,
        }
    }

    fn assistant() -> Message {
        let signed = Some(OpaqueData("sig".into()));
        Message {
            role: Role::Assistant,
            content: vec![
                Content::Thinking {
                    text: "plan".into(),
                    redacted: false,
                    opaque: signed.clone(),
                },
                Content::Thinking {
                    text: String::new(),
                    redacted: true,
                    opaque: signed.clone(),
                },
                Content::Thinking {
                    text: " ".into(),
                    redacted: false,
                    opaque: None,
                },
                Content::Text {
                    text: "answer".into(),
                    opaque: signed.clone(),
                },
                Content::ToolCall(ToolCall {
                    id: "call|1".into(),
                    name: "read".into(),
                    arguments: json!({}),
                    opaque: signed.clone(),
                }),
            ],
            opaque: signed,
        }
    }

    fn result() -> Message {
        message(
            Role::Tool,
            vec![Content::ToolResult(ToolResult {
                call_id: "call|1".into(),
                content: vec![text("out"), image(), image(), text("tail"), image()],
                is_error: false,
            })],
        )
    }

    fn normalize(id: &str) -> String {
        id.replace('|', "_")
    }

    #[test]
    fn the_same_model_keeps_replay_data_and_drops_only_empty_thinking() {
        let current = model("a");
        let out = prepare(
            vec![
                (assistant(), Some(current.clone()), None),
                (result(), None, None),
            ],
            &current,
            true,
            true,
            None,
            normalize,
        );
        let mut expected = assistant();
        expected.content.remove(2);
        assert_eq!(out, [expected, result()]);
    }

    #[test]
    fn another_model_loses_thinking_and_signatures_and_its_call_ids_are_normalized() {
        let out = prepare(
            vec![
                (assistant(), Some(model("b")), None),
                (result(), None, None),
            ],
            &model("a"),
            true,
            true,
            None,
            normalize,
        );
        assert_eq!(
            out[0],
            message(
                Role::Assistant,
                vec![
                    text("answer"),
                    Content::ToolCall(ToolCall {
                        id: "call_1".into(),
                        name: "read".into(),
                        arguments: json!({}),
                        opaque: None,
                    }),
                ],
            )
        );
        let Content::ToolResult(tool_res) = &out[1].content[0] else {
            panic!("tool result expected");
        };
        assert_eq!(tool_res.call_id, "call_1");

        let marker = OpaqueData("foreign_marker".into());
        let marked = prepare(
            vec![
                (assistant(), Some(model("b")), None),
                (result(), None, None),
            ],
            &model("a"),
            true,
            true,
            Some(&marker),
            normalize,
        );
        assert_eq!(
            marked[0].content[1],
            Content::ToolCall(ToolCall {
                id: "call_1".into(),
                name: "read".into(),
                arguments: json!({}),
                opaque: Some(marker),
            })
        );
    }

    #[test]
    fn images_become_one_placeholder_per_run_without_vision() {
        let user = message(Role::User, vec![image(), image(), text("look")]);
        let history = vec![
            (user.clone(), None, None),
            (assistant(), Some(model("a")), None),
            (result(), None, None),
        ];
        let current = model("a");
        assert_eq!(
            prepare(history.clone(), &current, true, true, None, normalize)[0],
            user
        );
        let out = prepare(history, &current, false, true, None, normalize);
        assert_eq!(out[0].content, [text(USER_IMAGE), text("look")]);
        let Content::ToolResult(result) = &out[2].content[0] else {
            panic!("tool result expected");
        };
        assert_eq!(
            result.content,
            [
                text("out"),
                text(TOOL_IMAGE),
                text("tail"),
                text(TOOL_IMAGE)
            ]
        );
    }

    #[test]
    fn foreign_history_deduplicates_call_ids_normalizes_args_and_drops_empty_assistant() {
        let foreign_call = |id: &str, name: &str, args: serde_json::Value| {
            message(
                Role::Assistant,
                vec![Content::ToolCall(ToolCall {
                    id: id.into(),
                    name: name.into(),
                    arguments: args,
                    opaque: None,
                })],
            )
        };
        let tool_res = |id: &str| {
            message(
                Role::Tool,
                vec![Content::ToolResult(ToolResult {
                    call_id: id.into(),
                    content: vec![text("ok")],
                    is_error: false,
                })],
            )
        };
        let thinking_only = message(
            Role::Assistant,
            vec![Content::Thinking {
                text: "foreign thought".into(),
                redacted: false,
                opaque: None,
            }],
        );
        let history = vec![
            (thinking_only, Some(model("claude")), None),
            (
                foreign_call("dup", "", json!("raw")),
                Some(model("claude")),
                None,
            ),
            (tool_res("dup"), None, None),
            (
                foreign_call("dup", "bash", json!({"cmd": "ls"})),
                Some(model("codex")),
                None,
            ),
            (tool_res("dup"), None, None),
        ];
        let out = prepare(history, &model("local"), true, true, None, normalize);
        // Empty thinking-only assistant was dropped; remaining 4 messages are 2 call+result pairs.
        assert_eq!(out.len(), 4);
        let Content::ToolCall(first_call) = &out[0].content[0] else {
            panic!("first call expected");
        };
        let Content::ToolResult(first_res) = &out[1].content[0] else {
            panic!("first result expected");
        };
        let Content::ToolCall(second_call) = &out[2].content[0] else {
            panic!("second call expected");
        };
        let Content::ToolResult(second_res) = &out[3].content[0] else {
            panic!("second result expected");
        };
        assert_eq!(first_call.name, "tool");
        assert!(first_call.arguments.is_object());
        assert_eq!(first_call.id, first_res.call_id);
        assert_eq!(second_call.id, second_res.call_id);
        assert_ne!(first_call.id, second_call.id);
    }

    #[test]
    fn prepare_with_origins_keeps_assistant_origins_and_marks_synthetic_entries_none() {
        let model_a = model("a");
        let model_b = model("b");
        let call_msg = message(
            Role::Assistant,
            vec![Content::ToolCall(ToolCall {
                id: "call_err".into(),
                name: "read".into(),
                arguments: json!({}),
                opaque: None,
            })],
        );
        let err_res = message(
            Role::Tool,
            vec![Content::ToolResult(ToolResult {
                call_id: "call_err".into(),
                content: vec![text("boom"), image()],
                is_error: true,
            })],
        );
        let dangling_call = message(
            Role::Assistant,
            vec![Content::ToolCall(ToolCall {
                id: "call_open".into(),
                name: "read".into(),
                arguments: json!({}),
                opaque: None,
            })],
        );
        let cancelled = message(Role::Assistant, vec![text("cancelled")]);

        let out = prepare_with_origins(
            vec![
                (message(Role::User, vec![text("hi")]), None, None),
                (call_msg, Some(model_a.clone()), Some(StopReason::ToolUse)),
                (err_res, None, None),
                (
                    cancelled,
                    Some(model_a.clone()),
                    Some(StopReason::Cancelled),
                ),
                (
                    dangling_call,
                    Some(model_b.clone()),
                    Some(StopReason::ToolUse),
                ),
            ],
            &model_b,
            true,
            false,
            None,
            normalize,
        );

        assert_eq!(out.len(), 6);
        assert_eq!(out[0].1, None);
        assert_eq!(out[1].1, Some(model_a));
        assert_eq!(out[2].1, None);
        // Extracted error image attachment user message is synthetic -> origin None.
        assert_eq!(out[3].0.role, Role::User);
        assert_eq!(out[3].1, None);
        // Cancelled assistant was dropped; next is model_b dangling call + synthetic tool result.
        assert_eq!(out[4].1, Some(model_b));
        assert_eq!(out[5].0.role, Role::Tool);
        assert_eq!(out[5].1, None);
    }
}
