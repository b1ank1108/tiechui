use tiechui_model::{Content, Message, OpaqueData, Role, ToolResult};
use tiechui_providers::ModelProvider;
use tiechui_session::ModelRef;

const PRE_SWITCH_HIGH_WATERMARK_PERCENT: u64 = 65;
const PRE_SWITCH_TARGET_WATERMARK_PERCENT: u64 = 50;
const PROTECTED_RECENT_TOOL_ROUNDS: usize = 5;
const TOOL_PREVIEW_HEAD_BYTES: usize = 256;
const TOOL_PREVIEW_TAIL_BYTES: usize = 256;

pub(crate) const CROSS_MODEL_IMAGE_OMITTED_TEXT: &str =
    "[Earlier image omitted after model switch.]";
const CROSS_MODEL_TOOL_OMITTED_MARKER: &str = "bytes omitted after model switch; re-read if needed";

pub(crate) fn trim_outbound_history(
    prepared: &mut [(Message, Option<ModelRef>)],
    target_model: &ModelRef,
    provider: Option<&dyn ModelProvider>,
    context_window: u64,
    reserve_tokens: u64,
) -> usize {
    if is_prefix_bound_target(target_model, provider) {
        return 0;
    }
    let Some(switch_index) = find_switch_index(prepared, target_model) else {
        return 0;
    };
    if has_signed_target_history(&prepared[..=switch_index], target_model) {
        return 0;
    }
    let Some((high_watermark, target_watermark)) = watermarks(context_window, reserve_tokens)
    else {
        return 0;
    };

    let tokens = measure_pre_switch(prepared, switch_index);
    let remaining_tokens: u64 = tokens.iter().copied().sum();
    if remaining_tokens <= high_watermark {
        return 0;
    }

    let trim_end = trimmable_prefix_len(prepared, switch_index);
    let mut state = TrimState {
        prepared,
        tokens,
        remaining_tokens,
        target_watermark,
        trimmed_count: 0,
    };
    state.run_pass(trim_end);
    state.trimmed_count
}

fn is_prefix_bound_target(target_model: &ModelRef, provider: Option<&dyn ModelProvider>) -> bool {
    provider.is_some_and(|p| p.warm_cache_preserves_thinking(&target_model.model))
        || is_prefix_bound_model_id(target_model)
}

fn is_prefix_bound_model_id(target_model: &ModelRef) -> bool {
    let qualified = target_model.model.0.as_str();
    let id = qualified
        .strip_prefix(&target_model.provider)
        .and_then(|rest| rest.strip_prefix('/'))
        .unwrap_or(qualified);
    id.to_ascii_lowercase().contains("claude")
}

fn has_signed_target_history(
    pre_switch: &[(Message, Option<ModelRef>)],
    target_model: &ModelRef,
) -> bool {
    pre_switch.iter().any(|(message, origin)| {
        message.role == Role::Assistant
            && origin.as_ref() == Some(target_model)
            && has_signed_replay_block(message)
    })
}

fn has_signed_replay_block(message: &Message) -> bool {
    message.opaque.as_ref().is_some_and(is_non_empty_opaque)
        || message.content.iter().any(is_signed_content_block)
}

fn is_non_empty_opaque(data: &OpaqueData) -> bool {
    !data.0.trim().is_empty()
}

fn is_plain_reasoning_field(data: &OpaqueData) -> bool {
    matches!(
        data.0.as_str(),
        "reasoning_content" | "reasoning" | "reasoning_text"
    )
}

fn is_signed_content_block(block: &Content) -> bool {
    match block {
        Content::Thinking { redacted: true, .. } => true,
        Content::Thinking {
            opaque: Some(data), ..
        } => is_non_empty_opaque(data) && !is_plain_reasoning_field(data),
        Content::Text {
            opaque: Some(data), ..
        } => is_non_empty_opaque(data),
        Content::ToolCall(call) => call.opaque.as_ref().is_some_and(is_non_empty_opaque),
        _ => false,
    }
}

fn find_switch_index(
    prepared: &[(Message, Option<ModelRef>)],
    target_model: &ModelRef,
) -> Option<usize> {
    let last_foreign = prepared.iter().rposition(|(message, origin)| {
        message.role == Role::Assistant && origin.as_ref().is_some_and(|m| m != target_model)
    })?;
    let mut end = last_foreign;
    while prepared
        .get(end + 1)
        .is_some_and(|(message, _)| message.role == Role::Tool)
    {
        end += 1;
    }
    (end > 0).then_some(end)
}

fn watermarks(context_window: u64, reserve_tokens: u64) -> Option<(u64, u64)> {
    let trigger = context_window.saturating_sub(reserve_tokens);
    if trigger == 0 {
        return None;
    }
    let high = ((u128::from(trigger) * u128::from(PRE_SWITCH_HIGH_WATERMARK_PERCENT)) / 100) as u64;
    let target =
        ((u128::from(trigger) * u128::from(PRE_SWITCH_TARGET_WATERMARK_PERCENT)) / 100) as u64;
    Some((high.max(1), target.max(1)))
}

fn measure_pre_switch(prepared: &[(Message, Option<ModelRef>)], switch_index: usize) -> Vec<u64> {
    prepared[..=switch_index]
        .iter()
        .map(|(message, _)| price_pre_switch_message(message))
        .collect()
}

fn price_pre_switch_message(message: &Message) -> u64 {
    match message.role {
        Role::User | Role::Assistant | Role::Tool => {
            tiechui_providers::estimate::messages([message])
        }
        Role::System => 0,
    }
}

fn is_tool_call_assistant(message: &Message) -> bool {
    message.role == Role::Assistant
        && message
            .content
            .iter()
            .any(|block| matches!(block, Content::ToolCall(_)))
}

fn trimmable_prefix_len(prepared: &[(Message, Option<ModelRef>)], switch_index: usize) -> usize {
    let tool_assistants: Vec<usize> = (0..=switch_index)
        .filter(|&index| is_tool_call_assistant(&prepared[index].0))
        .collect();
    if tool_assistants.is_empty() {
        switch_index + 1
    } else {
        let keep_from = tool_assistants
            .len()
            .saturating_sub(PROTECTED_RECENT_TOOL_ROUNDS);
        tool_assistants[keep_from]
    }
}

struct TrimState<'a> {
    prepared: &'a mut [(Message, Option<ModelRef>)],
    tokens: Vec<u64>,
    remaining_tokens: u64,
    target_watermark: u64,
    trimmed_count: usize,
}

impl TrimState<'_> {
    fn run_pass(&mut self, trim_end: usize) {
        for index in 0..trim_end {
            if self.remaining_tokens <= self.target_watermark {
                return;
            }
            if let Some(candidate) = omit_message_images(&self.prepared[index].0) {
                self.apply_replacement(index, candidate);
            }
        }
        for index in 0..trim_end {
            if self.remaining_tokens <= self.target_watermark {
                return;
            }
            if let Some(candidate) = truncate_tool_result_message(&self.prepared[index].0) {
                self.apply_replacement(index, candidate);
            }
        }
    }

    fn apply_replacement(&mut self, index: usize, candidate: Message) {
        let before = self.tokens[index];
        let after = price_pre_switch_message(&candidate);
        if after >= before {
            return;
        }
        self.prepared[index].0 = candidate;
        self.tokens[index] = after;
        self.remaining_tokens -= before - after;
        self.trimmed_count += 1;
    }
}

fn omit_images_in_blocks(blocks: &[Content]) -> Option<Vec<Content>> {
    let mut out: Vec<Content> = Vec::with_capacity(blocks.len());
    let mut changed = false;
    for block in blocks {
        if !matches!(block, Content::Image { .. }) {
            out.push(block.clone());
            continue;
        }
        changed = true;
        let last_is_placeholder = matches!(
            out.last(),
            Some(Content::Text { text, .. }) if text == CROSS_MODEL_IMAGE_OMITTED_TEXT
        );
        if !last_is_placeholder {
            out.push(Content::Text {
                text: CROSS_MODEL_IMAGE_OMITTED_TEXT.into(),
                opaque: None,
            });
        }
    }
    changed.then_some(out)
}

fn omit_message_images(message: &Message) -> Option<Message> {
    match message.role {
        Role::User => omit_images_in_blocks(&message.content).map(|content| Message {
            role: Role::User,
            content,
            opaque: message.opaque.clone(),
        }),
        Role::Tool => map_tool_results(message, omit_images_in_blocks),
        Role::Assistant | Role::System => None,
    }
}

fn truncate_tool_result_message(message: &Message) -> Option<Message> {
    (message.role == Role::Tool)
        .then(|| map_tool_results(message, truncate_tool_result_blocks))
        .flatten()
}

fn map_tool_results(
    message: &Message,
    transform: impl Fn(&[Content]) -> Option<Vec<Content>>,
) -> Option<Message> {
    let mut changed = false;
    let content = message
        .content
        .iter()
        .map(|block| match block {
            Content::ToolResult(result) => {
                if let Some(next) = transform(&result.content) {
                    changed = true;
                    Content::ToolResult(ToolResult {
                        call_id: result.call_id.clone(),
                        content: next,
                        is_error: result.is_error,
                    })
                } else {
                    block.clone()
                }
            }
            _ => block.clone(),
        })
        .collect();
    changed.then_some(Message {
        role: Role::Tool,
        content,
        opaque: message.opaque.clone(),
    })
}

fn flush_text_run(pending: &mut Vec<&str>, out: &mut Vec<Content>, changed: &mut bool) {
    if pending.is_empty() {
        return;
    }
    let truncated = if pending.len() == 1 {
        truncate_text_body(pending[0])
    } else {
        truncate_text_body(&pending.join("\n"))
    };
    if let Some(text) = truncated {
        *changed = true;
        out.push(Content::Text { text, opaque: None });
    } else {
        out.extend(pending.iter().map(|part| Content::Text {
            text: (*part).to_owned(),
            opaque: None,
        }));
    }
    pending.clear();
}

fn truncate_tool_result_blocks(blocks: &[Content]) -> Option<Vec<Content>> {
    let mut out = Vec::with_capacity(blocks.len());
    let mut pending = Vec::new();
    let mut changed = false;
    for block in blocks {
        match block {
            Content::Text { text, opaque: None } if text != CROSS_MODEL_IMAGE_OMITTED_TEXT => {
                pending.push(text.as_str());
            }
            _ => {
                flush_text_run(&mut pending, &mut out, &mut changed);
                out.push(block.clone());
            }
        }
    }
    flush_text_run(&mut pending, &mut out, &mut changed);
    changed.then_some(out)
}

fn utf8_head_prefix(text: &str, max_bytes: usize) -> &str {
    let mut end = max_bytes.min(text.len());
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

fn utf8_tail_suffix(text: &str, max_bytes: usize) -> &str {
    let mut start = text.len().saturating_sub(max_bytes);
    while start < text.len() && !text.is_char_boundary(start) {
        start += 1;
    }
    &text[start..]
}

fn truncate_text_body(text: &str) -> Option<String> {
    if text.contains(CROSS_MODEL_TOOL_OMITTED_MARKER) {
        return None;
    }
    let head = utf8_head_prefix(text, TOOL_PREVIEW_HEAD_BYTES);
    let tail = utf8_tail_suffix(text, TOOL_PREVIEW_TAIL_BYTES);
    let kept = head.len().saturating_add(tail.len());
    if kept >= text.len() {
        return None;
    }
    let omitted = text.len() - kept;
    let truncated =
        format!("{head}\n\n[... {omitted} {CROSS_MODEL_TOOL_OMITTED_MARKER} ...]\n\n{tail}");
    (truncated.len() < text.len()).then_some(truncated)
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use tiechui_model::{Content, ModelId, Role, ToolCall, ToolResult};

    use super::*;

    fn model(provider: &str, name: &str) -> ModelRef {
        ModelRef {
            provider: provider.into(),
            model: ModelId(format!("{provider}/{name}")),
        }
    }

    fn text_msg(role: Role, text: &str) -> Message {
        Message {
            role,
            content: vec![Content::Text {
                text: text.into(),
                opaque: None,
            }],
            opaque: None,
        }
    }

    const PNG_1X1_B64: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR4nGP4z8DwHwAFAAH/iZk9HQAAAABJRU5ErkJggg==";

    fn unparseable_fallback_image() -> Content {
        Content::Image {
            mime_type: "image/png".into(),
            data: "FALLBACK_LARGE_IMAGE_PAYLOAD".into(),
        }
    }

    fn small_1x1_png() -> Content {
        Content::Image {
            mime_type: "image/png".into(),
            data: PNG_1X1_B64.into(),
        }
    }

    fn tool_round(
        id: &str,
        origin: &ModelRef,
        body: String,
        with_image: bool,
    ) -> [(Message, Option<ModelRef>); 2] {
        let mut result_content = vec![Content::Text {
            text: body,
            opaque: None,
        }];
        if with_image {
            result_content.push(unparseable_fallback_image());
        }
        [
            (
                Message {
                    role: Role::Assistant,
                    content: vec![Content::ToolCall(ToolCall {
                        id: id.into(),
                        name: "read".into(),
                        arguments: json!({"path": id}),
                        opaque: None,
                    })],
                    opaque: None,
                },
                Some(origin.clone()),
            ),
            (
                Message {
                    role: Role::Tool,
                    content: vec![Content::ToolResult(ToolResult {
                        call_id: id.into(),
                        content: result_content,
                        is_error: false,
                    })],
                    opaque: None,
                },
                None,
            ),
        ]
    }

    fn tool_result_text(msg: &Message) -> String {
        msg.content
            .iter()
            .filter_map(|block| match block {
                Content::ToolResult(res) => Some(
                    res.content
                        .iter()
                        .filter_map(|part| match part {
                            Content::Text { text, .. } => Some(text.as_str()),
                            _ => None,
                        })
                        .collect::<Vec<_>>()
                        .join("\n"),
                ),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn has_image(msg: &Message) -> bool {
        msg.content.iter().any(|block| match block {
            Content::Image { .. } => true,
            Content::ToolResult(res) => res
                .content
                .iter()
                .any(|part| matches!(part, Content::Image { .. })),
            _ => false,
        })
    }

    #[test]
    fn cross_model_trim_omits_older_images_then_truncates_older_tool_results_and_protects_recent_five()
     {
        let model_a = model("mock", "alpha");
        let model_b = model("mock", "beta");

        let mut prepared = vec![(
            Message {
                role: Role::User,
                content: vec![
                    Content::Text {
                        text: "initial user prompt".into(),
                        opaque: None,
                    },
                    unparseable_fallback_image(),
                ],
                opaque: None,
            },
            None,
        )];
        let old_body_1 = format!("HEAD1-{}-TAIL1", "a".repeat(21_000));
        let old_body_2 = format!("HEAD2-{}-TAIL2", "b".repeat(21_000));
        prepared.extend(tool_round("c1", &model_a, old_body_1, true));
        prepared.extend(tool_round("c2", &model_a, old_body_2.clone(), false));
        for i in 3..=7 {
            let body = format!("RECENT{i}-{}-END{i}", "r".repeat(2_800));
            prepared.extend(tool_round(&format!("c{i}"), &model_a, body, false));
        }
        prepared.push((text_msg(Role::User, "after switch prompt"), None));

        let trimmed = trim_outbound_history(&mut prepared, &model_b, None, 30_000, 0);
        assert_eq!(trimmed, 3);

        assert!(!has_image(&prepared[0].0));
        assert_eq!(
            prepared[0].0.content,
            vec![
                Content::Text {
                    text: "initial user prompt".into(),
                    opaque: None,
                },
                Content::Text {
                    text: CROSS_MODEL_IMAGE_OMITTED_TEXT.into(),
                    opaque: None,
                },
            ]
        );

        assert!(!has_image(&prepared[2].0));
        let r1_text = tool_result_text(&prepared[2].0);
        assert!(r1_text.contains("HEAD1-"));
        assert!(r1_text.contains("-TAIL1"));
        assert!(r1_text.contains("bytes omitted"));
        assert!(r1_text.contains(CROSS_MODEL_IMAGE_OMITTED_TEXT));

        assert_eq!(tool_result_text(&prepared[4].0), old_body_2);

        for (offset, round_num) in (3..=7).enumerate() {
            let tool_idx = 6 + offset * 2;
            let expected = format!("RECENT{round_num}-{}-END{round_num}", "r".repeat(2_800));
            assert_eq!(tool_result_text(&prepared[tool_idx].0), expected);
        }
    }

    struct StubProvider {
        preserves_thinking: bool,
    }

    #[async_trait::async_trait]
    impl ModelProvider for StubProvider {
        fn capabilities(&self, _: &ModelId) -> tiechui_model::ModelCapabilities {
            tiechui_model::ModelCapabilities {
                context_window: 30_000,
                max_output: 1000,
                reasoning: true,
                images: true,
            }
        }

        fn warm_cache_preserves_thinking(&self, _: &ModelId) -> bool {
            self.preserves_thinking
        }

        async fn stream(
            &self,
            _: tiechui_model::ModelRequest,
            _: tokio_util::sync::CancellationToken,
        ) -> Result<
            futures::stream::BoxStream<
                'static,
                Result<tiechui_model::StreamEvent, tiechui_providers::ProviderError>,
            >,
            tiechui_providers::ProviderError,
        > {
            unreachable!("stub provider never streams")
        }
    }

    #[test]
    fn cross_model_trim_skips_same_model_below_watermark_and_zero_trigger() {
        let model_a = model("mock", "alpha");
        let model_b = model("mock", "beta");

        let mut same_model = vec![(
            Message {
                role: Role::User,
                content: vec![unparseable_fallback_image()],
                opaque: None,
            },
            None,
        )];
        same_model.extend(tool_round("c1", &model_a, "x".repeat(20_000), true));
        let snapshot = same_model.clone();
        assert_eq!(
            trim_outbound_history(&mut same_model, &model_a, None, 10_000, 0),
            0
        );
        assert_eq!(same_model, snapshot);

        let mut under_high = vec![(
            Message {
                role: Role::User,
                content: vec![
                    Content::Text {
                        text: "short prompt".into(),
                        opaque: None,
                    },
                    unparseable_fallback_image(),
                ],
                opaque: None,
            },
            None,
        )];
        under_high.extend(tool_round("c1", &model_a, "y".repeat(3_500), false));
        let under_snapshot = under_high.clone();
        assert_eq!(
            trim_outbound_history(&mut under_high, &model_b, None, 10_000, 0),
            0
        );
        assert_eq!(under_high, under_snapshot);

        let mut zero_trigger = same_model;
        let zero_snapshot = zero_trigger.clone();
        assert_eq!(
            trim_outbound_history(&mut zero_trigger, &model_b, None, 10_000, 16_384),
            0
        );
        assert_eq!(zero_trigger, zero_snapshot);
    }

    #[test]
    fn cross_model_trim_always_protects_recent_five_tool_rounds_even_above_high_watermark() {
        let model_a = model("mock", "alpha");
        let model_b = model("mock", "beta");

        let mut with_older_user = vec![(
            Message {
                role: Role::User,
                content: vec![unparseable_fallback_image()],
                opaque: None,
            },
            None,
        )];
        for i in 1..=5 {
            let body = format!("KEEP{i}-{}-TAIL{i}", "k".repeat(14_000));
            with_older_user.extend(tool_round(&format!("c{i}"), &model_a, body, i <= 2));
        }
        let recent_before = with_older_user[1..].to_vec();
        assert_eq!(
            trim_outbound_history(&mut with_older_user, &model_b, None, 20_000, 0),
            1
        );
        assert!(!has_image(&with_older_user[0].0));
        assert_eq!(with_older_user[1..], recent_before);

        let mut only_recent = Vec::new();
        for i in 1..=5 {
            let body = format!("KEEP{i}-{}-TAIL{i}", "s".repeat(14_000));
            only_recent.extend(tool_round(&format!("c{i}"), &model_a, body, i <= 2));
        }
        let only_recent_before = only_recent.clone();
        assert_eq!(
            trim_outbound_history(&mut only_recent, &model_b, None, 20_000, 0),
            0
        );
        assert_eq!(only_recent, only_recent_before);
    }

    #[test]
    fn cross_model_trim_stays_consistent_across_signed_post_switch_turns_and_skips_return_to_signed_model()
     {
        let model_a = model("mock", "alpha");
        let model_b = model("mock", "beta");
        let model_c = model("mock", "gamma");
        let non_prefix_bound_provider = StubProvider {
            preserves_thinking: false,
        };

        let mut pre_switch = vec![(
            Message {
                role: Role::User,
                content: vec![unparseable_fallback_image()],
                opaque: None,
            },
            None,
        )];
        pre_switch.extend(tool_round("c1", &model_a, "x".repeat(21_000), false));
        for i in 2..=6 {
            pre_switch.extend(tool_round(
                &format!("c{i}"),
                &model_a,
                "ok".repeat(50),
                false,
            ));
        }
        pre_switch.push((
            text_msg(Role::Assistant, "done on a"),
            Some(model_a.clone()),
        ));

        let mut step1 = pre_switch.clone();
        step1.push((text_msg(Role::User, "start on b"), None));
        assert_eq!(
            trim_outbound_history(
                &mut step1,
                &model_b,
                Some(&non_prefix_bound_provider),
                10_000,
                0,
            ),
            2
        );
        assert!(!has_image(&step1[0].0));
        assert!(tool_result_text(&step1[2].0).contains(CROSS_MODEL_TOOL_OMITTED_MARKER));

        let b_signed_assistant = Message {
            role: Role::Assistant,
            content: vec![
                Content::Thinking {
                    text: "encrypted b reasoning".into(),
                    redacted: false,
                    opaque: Some(OpaqueData("enc-sig-from-b".into())),
                },
                Content::ToolCall(ToolCall {
                    id: "b_call_1".into(),
                    name: "read".into(),
                    arguments: json!({"path": "b.rs"}),
                    opaque: Some(OpaqueData(
                        r#"{"google":{"thought_signature":"sig-b-1"}}"#.into(),
                    )),
                }),
            ],
            opaque: Some(OpaqueData("resp-opaque-b".into())),
        };
        let b_tool_result = Message {
            role: Role::Tool,
            content: vec![Content::ToolResult(ToolResult {
                call_id: "b_call_1".into(),
                content: vec![Content::Text {
                    text: "b result".into(),
                    opaque: None,
                }],
                is_error: false,
            })],
            opaque: None,
        };

        let mut step2 = pre_switch;
        step2.push((text_msg(Role::User, "start on b"), None));
        step2.push((b_signed_assistant.clone(), Some(model_b.clone())));
        step2.push((b_tool_result, None));
        step2.push((text_msg(Role::User, "continue on b"), None));
        assert_eq!(
            trim_outbound_history(
                &mut step2,
                &model_b,
                Some(&non_prefix_bound_provider),
                10_000,
                0,
            ),
            2
        );
        assert_eq!(step2[..14], step1[..14]);
        assert_eq!(step2[15].0, b_signed_assistant);

        let mut return_to_signed_a = vec![(
            Message {
                role: Role::User,
                content: vec![unparseable_fallback_image()],
                opaque: None,
            },
            None,
        )];
        return_to_signed_a.extend(tool_round("c1", &model_c, "x".repeat(21_000), false));
        for i in 2..=6 {
            return_to_signed_a.extend(tool_round(
                &format!("c{i}"),
                &model_c,
                "ok".repeat(50),
                false,
            ));
        }
        return_to_signed_a.push((
            Message {
                role: Role::Assistant,
                content: vec![
                    Content::Thinking {
                        text: "signed a thought".into(),
                        redacted: false,
                        opaque: Some(OpaqueData("sig-from-a".into())),
                    },
                    Content::Text {
                        text: "reply from a".into(),
                        opaque: None,
                    },
                ],
                opaque: None,
            },
            Some(model_a.clone()),
        ));
        return_to_signed_a.push((text_msg(Role::Assistant, "from b"), Some(model_b)));
        return_to_signed_a.push((text_msg(Role::User, "return to a"), None));
        let return_snapshot = return_to_signed_a.clone();
        assert_eq!(
            trim_outbound_history(&mut return_to_signed_a, &model_a, None, 10_000, 0),
            0
        );
        assert_eq!(return_to_signed_a, return_snapshot);
    }

    #[test]
    fn cross_model_trim_counts_user_text_toward_watermarks_and_refuses_to_grow_small_user_images() {
        let model_a = model("mock", "alpha");
        let model_b = model("mock", "beta");

        let mut user_text_triggers = vec![
            (
                Message {
                    role: Role::User,
                    content: vec![
                        Content::Text {
                            text: "user context ".repeat(1_000),
                            opaque: None,
                        },
                        unparseable_fallback_image(),
                    ],
                    opaque: None,
                },
                None,
            ),
            (text_msg(Role::Assistant, "ack"), Some(model_a.clone())),
        ];
        assert_eq!(
            trim_outbound_history(&mut user_text_triggers, &model_b, None, 10_000, 0),
            1
        );
        assert!(!has_image(&user_text_triggers[0].0));

        let mut user_text_drives_target = vec![(
            Message {
                role: Role::User,
                content: vec![
                    Content::Text {
                        text: "user context ".repeat(1_000),
                        opaque: None,
                    },
                    unparseable_fallback_image(),
                ],
                opaque: None,
            },
            None,
        )];
        user_text_drives_target.extend(tool_round("c1", &model_a, "x".repeat(14_000), false));
        for i in 2..=6 {
            user_text_drives_target.extend(tool_round(
                &format!("c{i}"),
                &model_a,
                "z".repeat(100),
                false,
            ));
        }
        assert_eq!(
            trim_outbound_history(&mut user_text_drives_target, &model_b, None, 12_000, 0),
            2
        );
        assert!(!has_image(&user_text_drives_target[0].0));
        assert!(
            tool_result_text(&user_text_drives_target[2].0)
                .contains(CROSS_MODEL_TOOL_OMITTED_MARKER)
        );

        let mut small_user_image = vec![
            (
                Message {
                    role: Role::User,
                    content: vec![
                        Content::Text {
                            text: "prompt context ".repeat(1_600),
                            opaque: None,
                        },
                        small_1x1_png(),
                    ],
                    opaque: None,
                },
                None,
            ),
            (text_msg(Role::Assistant, "ack"), Some(model_a)),
        ];
        let small_snapshot = small_user_image.clone();
        assert_eq!(
            trim_outbound_history(&mut small_user_image, &model_b, None, 10_000, 0),
            0
        );
        assert_eq!(small_user_image, small_snapshot);
    }

    fn c_a_b_history(
        model_c: &ModelRef,
        model_a: &ModelRef,
        model_b: &ModelRef,
        a_message: Message,
    ) -> Vec<(Message, Option<ModelRef>)> {
        let mut prepared = vec![(
            Message {
                role: Role::User,
                content: vec![unparseable_fallback_image()],
                opaque: None,
            },
            None,
        )];
        prepared.extend(tool_round("c1", model_c, "x".repeat(14_000), false));
        prepared.push((a_message, Some(model_a.clone())));
        prepared.push((text_msg(Role::Assistant, "from b"), Some(model_b.clone())));
        prepared
    }

    #[test]
    fn cross_model_trim_skips_prefix_bound_and_signed_target_models_but_trims_plain_reasoning() {
        let model_c = model("mock", "gamma");
        let model_a = model("mock", "alpha");
        let model_b = model("mock", "beta");

        let signed_cases = [
            Message {
                role: Role::Assistant,
                content: vec![
                    Content::Thinking {
                        text: String::new(),
                        redacted: true,
                        opaque: Some(OpaqueData("redacted-blob".into())),
                    },
                    Content::Text {
                        text: "answer".into(),
                        opaque: None,
                    },
                ],
                opaque: None,
            },
            Message {
                role: Role::Assistant,
                content: vec![
                    Content::Thinking {
                        text: "thought".into(),
                        redacted: false,
                        opaque: Some(OpaqueData("anthropic-or-gemini-sig".into())),
                    },
                    Content::Text {
                        text: "answer".into(),
                        opaque: None,
                    },
                ],
                opaque: None,
            },
            Message {
                role: Role::Assistant,
                content: vec![Content::ToolCall(ToolCall {
                    id: "tc_signed".into(),
                    name: "read".into(),
                    arguments: json!({}),
                    opaque: Some(OpaqueData(
                        r#"{"google":{"thought_signature":"sig-1"}}"#.into(),
                    )),
                })],
                opaque: None,
            },
            Message {
                role: Role::Assistant,
                content: vec![Content::Text {
                    text: "signed text".into(),
                    opaque: Some(OpaqueData(
                        r#"{"google":{"thought_signature":"sig-2"}}"#.into(),
                    )),
                }],
                opaque: None,
            },
        ];

        for a_msg in signed_cases {
            let mut prepared = c_a_b_history(&model_c, &model_a, &model_b, a_msg);
            let snapshot = prepared.clone();
            assert_eq!(
                trim_outbound_history(&mut prepared, &model_a, None, 10_000, 0),
                0
            );
            assert_eq!(prepared, snapshot);
        }

        let mut for_anthropic = vec![(
            Message {
                role: Role::User,
                content: vec![unparseable_fallback_image()],
                opaque: None,
            },
            None,
        )];
        for_anthropic.extend(tool_round("c1", &model_c, "x".repeat(14_000), false));
        let anthropic_provider = StubProvider {
            preserves_thinking: true,
        };
        assert_eq!(
            trim_outbound_history(
                &mut for_anthropic,
                &model_b,
                Some(&anthropic_provider),
                10_000,
                0,
            ),
            0
        );

        let claude_target = model("gateway", "anthropic/claude-sonnet-4-6");
        assert_eq!(
            trim_outbound_history(&mut for_anthropic, &claude_target, None, 10_000, 0),
            0
        );

        let plain_reasoning_a = Message {
            role: Role::Assistant,
            content: vec![
                Content::Thinking {
                    text: "plain reasoning".into(),
                    redacted: false,
                    opaque: Some(OpaqueData("reasoning_content".into())),
                },
                Content::Text {
                    text: "plain answer".into(),
                    opaque: None,
                },
            ],
            opaque: None,
        };
        let mut plain_prepared = c_a_b_history(&model_c, &model_a, &model_b, plain_reasoning_a);
        assert!(trim_outbound_history(&mut plain_prepared, &model_a, None, 10_000, 0) > 0);
        assert!(!has_image(&plain_prepared[0].0));
    }

    #[test]
    fn cross_model_trim_preserves_post_switch_turns_and_handles_multibyte_utf8_safely() {
        let model_a = model("mock", "alpha");
        let model_b = model("mock", "beta");

        let utf8_body = format!("前缀🚀{}尾部🎯", "中文测试字符".repeat(8_500));
        let post_switch_body = "post-switch-keep-".repeat(400);
        let mut prepared = vec![(
            Message {
                role: Role::User,
                content: vec![unparseable_fallback_image(), unparseable_fallback_image()],
                opaque: None,
            },
            None,
        )];
        prepared.extend(tool_round("c_old", &model_a, utf8_body, false));
        for i in 1..=5 {
            prepared.extend(tool_round(
                &format!("c_recent_{i}"),
                &model_a,
                "ok".repeat(40),
                false,
            ));
        }
        prepared.push((
            Message {
                role: Role::User,
                content: vec![unparseable_fallback_image()],
                opaque: None,
            },
            None,
        ));
        prepared.extend(tool_round(
            "c_new",
            &model_b,
            post_switch_body.clone(),
            true,
        ));

        let trimmed = trim_outbound_history(&mut prepared, &model_b, None, 20_000, 0);
        assert_eq!(trimmed, 2);
        assert_eq!(
            prepared[0].0.content,
            vec![Content::Text {
                text: CROSS_MODEL_IMAGE_OMITTED_TEXT.into(),
                opaque: None,
            }]
        );
        let old_text = tool_result_text(&prepared[2].0);
        assert!(old_text.starts_with("前缀🚀"));
        assert!(old_text.ends_with("尾部🎯"));
        assert!(old_text.contains(CROSS_MODEL_TOOL_OMITTED_MARKER));

        assert!(has_image(&prepared[13].0));
        assert!(has_image(&prepared[15].0));
        assert_eq!(tool_result_text(&prepared[15].0), post_switch_body);
    }
}
