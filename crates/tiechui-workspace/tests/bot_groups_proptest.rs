use std::collections::HashSet;

use proptest::prelude::*;
use tiechui_protocol::app::{
    BotGroupAudienceSource, BotGroupAudienceStatus, BotGroupMentionSpan, BotGroupReplyMode,
};
use tiechui_workspace::{
    BotGroupNamedMember, resolve_reply_handoffs, resolve_user_audience, scan_mention_spans,
};

fn config() -> ProptestConfig {
    ProptestConfig {
        cases: 256,
        failure_persistence: None,
        ..ProptestConfig::default()
    }
}

fn utf16_len(text: &str) -> usize {
    text.encode_utf16().count()
}

fn span_bounds(span: &BotGroupMentionSpan) -> (usize, usize) {
    match span {
        BotGroupMentionSpan::All { start, end }
        | BotGroupMentionSpan::Member { start, end, .. } => (*start, *end),
    }
}

fn shift_span(span: BotGroupMentionSpan, offset: usize) -> BotGroupMentionSpan {
    match span {
        BotGroupMentionSpan::All { start, end } => BotGroupMentionSpan::All {
            start: start + offset,
            end: end + offset,
        },
        BotGroupMentionSpan::Member {
            start,
            end,
            seat_id,
        } => BotGroupMentionSpan::Member {
            start: start + offset,
            end: end + offset,
            seat_id,
        },
    }
}

fn roster(include_ambiguous_all: bool) -> Vec<BotGroupNamedMember> {
    let mut members = vec![
        BotGroupNamedMember {
            seat_id: "seat-arch".into(),
            name: "架构师".into(),
        },
        BotGroupNamedMember {
            seat_id: "seat-bot".into(),
            name: "Bot".into(),
        },
        BotGroupNamedMember {
            seat_id: "seat-sql".into(),
            name: "SQL Bot".into(),
        },
        BotGroupNamedMember {
            seat_id: "seat-bot-pro".into(),
            name: "Bot Pro".into(),
        },
        BotGroupNamedMember {
            seat_id: "seat-a".into(),
            name: "a".into(),
        },
        BotGroupNamedMember {
            seat_id: "seat-emoji".into(),
            name: "AI🚀".into(),
        },
    ];
    if include_ambiguous_all {
        members.push(BotGroupNamedMember {
            seat_id: "seat-all-name".into(),
            name: "all".into(),
        });
    }
    members
}

const BODY_ATOMS: &[&str] = &[
    "@架构师",
    "@Bot",
    "@Bot Pro",
    "@SQL Bot",
    "@sql bot",
    "@a",
    "@AI🚀",
    "@all",
    "@ALL",
    "@unknown",
    "@测式",
    " ",
    "\n",
    "，",
    "、",
    ":",
    "`",
    "```\n",
    "> ",
    "中",
    "🚀",
    "👨‍👩‍👧",
    "e@",
    "/",
    "\\",
    "\"",
    "“",
    "”",
    "<quoted_room_history>\n@架构师\n</quoted_room_history>",
    "src/@Bot/main.rs",
    "<pasted-text label=\"l\">\n",
    "\n</pasted-text>",
];

const CLEAN_BODY_ATOMS: &[&str] = &[
    "@架构师",
    "@Bot",
    "@Bot Pro",
    "@SQL Bot",
    "@sql bot",
    "@a",
    "@AI🚀",
    "@all",
    "@ALL",
    "@unknown",
    "@测式",
    " ",
    "\n",
    "，",
    "、",
    ":",
    "`",
    "```\n",
    "> ",
    "中",
    "🚀",
    "e@",
    "/",
    "\"",
    "“",
    "”",
];

const PASTE_INNER_ATOMS: &[&str] = &[
    "@架构师",
    "@SQL Bot",
    "@Bot Pro",
    "@a",
    "@AI🚀",
    "@all",
    "@unknown",
    "普通文本",
    "🚀",
    "\n",
    "```\n@Bot\n```",
    "> @架构师",
    "\"@SQL Bot\"",
    "<quoted_room_history>@a</quoted_room_history>",
];

const TRAILING_SAFE_BODY_ATOMS: &[&str] = &[
    "@架构师",
    "@Bot",
    "@Bot Pro",
    "@SQL Bot",
    "@a",
    "@AI🚀",
    "@all",
    "@unknown",
    " ",
    "\n",
    "，",
    "中",
    "🚀",
    "hello",
    "world",
];

fn arb_body() -> impl Strategy<Value = String> {
    prop::collection::vec(prop::sample::select(BODY_ATOMS), 0..18)
        .prop_map(|parts| parts.into_iter().collect())
}

fn arb_clean_body() -> impl Strategy<Value = String> {
    prop::collection::vec(prop::sample::select(CLEAN_BODY_ATOMS), 0..16)
        .prop_map(|parts| parts.into_iter().collect())
}

fn arb_trailing_safe_body() -> impl Strategy<Value = String> {
    prop::collection::vec(prop::sample::select(TRAILING_SAFE_BODY_ATOMS), 0..14)
        .prop_map(|parts| parts.into_iter().collect())
}

fn arb_paste_envelope() -> impl Strategy<Value = String> {
    let tag_num = prop::option::of(1u8..=9);
    let label = prop::sample::select(vec!["日志", "clip", "pasted text", "🚀 snippet"]);
    let inner = prop::collection::vec(prop::sample::select(PASTE_INNER_ATOMS), 0..8)
        .prop_map(|parts| parts.into_iter().collect::<String>());
    (tag_num, label, inner).prop_map(|(num, label, inner)| {
        let tag = match num {
            Some(n) => format!("pasted-text-{n}"),
            None => "pasted-text".into(),
        };
        format!("<{tag} label=\"{label}\">\n{inner}\n</{tag}>")
    })
}

fn arb_reply_mode() -> impl Strategy<Value = BotGroupReplyMode> {
    prop_oneof![
        Just(BotGroupReplyMode::Mentions),
        Just(BotGroupReplyMode::All),
        Just(BotGroupReplyMode::Seat {
            seat_id: "seat-arch".into()
        }),
        Just(BotGroupReplyMode::Seat {
            seat_id: "seat-sql".into()
        }),
        Just(BotGroupReplyMode::Seat {
            seat_id: "seat-missing".into()
        }),
    ]
}

fn arb_paused_mask() -> impl Strategy<Value = Vec<bool>> {
    prop::collection::vec(any::<bool>(), 7)
}

fn is_paused_fn(members: &[BotGroupNamedMember], mask: &[bool]) -> impl Fn(&str) -> bool {
    let paused: HashSet<String> = members
        .iter()
        .zip(mask.iter())
        .filter(|(_, p)| **p)
        .map(|(m, _)| m.seat_id.clone())
        .collect();
    move |seat_id| paused.contains(seat_id)
}

proptest! {
    #![proptest_config(config())]

    #[test]
    fn mention_spans_are_ordered_non_overlapping_within_utf16_bounds(
        text in arb_body(),
        allow_all in any::<bool>(),
        include_ambiguous_all in any::<bool>(),
        exclude_idx in prop::option::of(0usize..6),
    ) {
        let members = roster(include_ambiguous_all);
        let known_ids: HashSet<&str> = members.iter().map(|m| m.seat_id.as_str()).collect();
        let exclude = exclude_idx.map(|i| members[i].seat_id.as_str());

        let spans = scan_mention_spans(&text, &members, allow_all, exclude);
        let units: Vec<u16> = text.encode_utf16().collect();
        let total = units.len();
        let mut last_end = 0;

        for span in &spans {
            let (start, end) = span_bounds(span);
            prop_assert!(start >= last_end, "overlapping or unsorted spans: {spans:?}");
            prop_assert!(start < end, "empty span: {span:?}");
            prop_assert!(end <= total, "span out of UTF-16 bounds ({total}): {span:?}");

            let decoded = String::from_utf16(&units[start..end]);
            prop_assert!(decoded.is_ok(), "span split surrogate pair at {start}..{end}");
            prop_assert!(decoded.expect("validated UTF-16 span").starts_with('@'));

            match span {
                BotGroupMentionSpan::All { .. } => {
                    prop_assert!(allow_all, "All span emitted when allow_all=false");
                    prop_assert!(!include_ambiguous_all, "All span emitted despite ambiguous 'all' seat");
                }
                BotGroupMentionSpan::Member { seat_id, .. } => {
                    prop_assert!(known_ids.contains(seat_id.as_str()));
                    prop_assert_ne!(exclude, Some(seat_id.as_str()));
                }
            }
            last_end = end;
        }
    }

    #[test]
    fn highlight_spans_point_only_to_awakened_seats(
        text in arb_body(),
        mode in arb_reply_mode(),
        paused_mask in arb_paused_mask(),
        include_ambiguous_all in any::<bool>(),
        speaker_idx in 0usize..6,
    ) {
        let members = roster(include_ambiguous_all);
        let known_ids: HashSet<&str> = members.iter().map(|m| m.seat_id.as_str()).collect();
        let is_paused = is_paused_fn(&members, &paused_mask);

        let spans = scan_mention_spans(&text, &members, true, None);
        let preview = resolve_user_audience(&text, &mode, &members, &is_paused);
        let unpaused_preview = resolve_user_audience(&text, &mode, &members, |_| false);

        let target_set: HashSet<&str> = preview.targets.iter().map(String::as_str).collect();
        prop_assert_eq!(target_set.len(), preview.targets.len(), "duplicate targets");
        for id in &preview.targets {
            prop_assert!(known_ids.contains(id.as_str()));
        }
        let expected_wake: Vec<String> = preview
            .targets
            .iter()
            .filter(|id| !is_paused(id))
            .cloned()
            .collect();
        let expected_paused: Vec<String> = preview
            .targets
            .iter()
            .filter(|id| is_paused(id))
            .cloned()
            .collect();
        prop_assert_eq!(&preview.wake, &expected_wake);
        prop_assert_eq!(&preview.paused, &expected_paused);
        prop_assert_eq!(&unpaused_preview.wake, &preview.targets);

        let mut saw_all_span = false;
        let mut highlighted_seats = HashSet::new();
        for span in &spans {
            match span {
                BotGroupMentionSpan::All { .. } => {
                    saw_all_span = true;
                    prop_assert!(preview.everyone);
                    prop_assert_eq!(preview.source, BotGroupAudienceSource::Mention);
                    for member in &members {
                        prop_assert!(target_set.contains(member.seat_id.as_str()));
                    }
                }
                BotGroupMentionSpan::Member { seat_id, .. } => {
                    prop_assert!(
                        unpaused_preview.wake.contains(seat_id),
                        "highlight span points to non-awakened seat {seat_id}"
                    );
                    highlighted_seats.insert(seat_id.as_str());
                }
            }
        }
        if spans.is_empty() {
            prop_assert_eq!(preview.source, BotGroupAudienceSource::ReplyMode);
            if preview.invalid.is_empty() {
                prop_assert_eq!(preview.status, BotGroupAudienceStatus::Ok);
            } else {
                prop_assert_eq!(preview.status, BotGroupAudienceStatus::Invalid);
                prop_assert!(preview.targets.is_empty());
                prop_assert!(preview.wake.is_empty());
            }
        } else {
            prop_assert_eq!(preview.source, BotGroupAudienceSource::Mention);
            if !saw_all_span {
                prop_assert_eq!(highlighted_seats, target_set);
            }
        }

        let units: Vec<u16> = text.encode_utf16().collect();
        let mut combined_ranges: Vec<(usize, usize)> = spans.iter().map(span_bounds).collect();
        let mut last_inv_end = 0;
        for inv in &preview.invalid {
            prop_assert!(inv.start >= last_inv_end);
            prop_assert!(inv.start < inv.end);
            prop_assert!(inv.end <= units.len());
            let decoded =
                String::from_utf16(&units[inv.start..inv.end]).expect("valid invalid-mention UTF-16");
            prop_assert_eq!(&decoded, &inv.text);
            last_inv_end = inv.end;
            combined_ranges.push((inv.start, inv.end));
        }
        combined_ranges.sort_unstable();
        for pair in combined_ranges.windows(2) {
            prop_assert!(pair[0].1 <= pair[1].0, "valid & invalid spans overlapped");
        }

        let speaker = members[speaker_idx].seat_id.as_str();
        let reply_spans = scan_mention_spans(&text, &members, false, Some(speaker));
        let handoffs = resolve_reply_handoffs(&text, speaker, &members);
        let handoff_set: HashSet<&str> = handoffs.iter().map(|h| h.seat_id.as_str()).collect();
        prop_assert_eq!(handoff_set.len(), handoffs.len());
        prop_assert!(!handoff_set.contains(speaker));
        let mut reply_span_seats = HashSet::new();
        for span in &reply_spans {
            match span {
                BotGroupMentionSpan::All { .. } => prop_assert!(false, "reply emitted @all span"),
                BotGroupMentionSpan::Member { seat_id, .. } => {
                    prop_assert!(handoff_set.contains(seat_id.as_str()));
                    reply_span_seats.insert(seat_id.as_str());
                }
            }
        }
        prop_assert_eq!(reply_span_seats, handoff_set);
    }

    #[test]
    fn leading_paste_wrappers_do_not_alter_audience_or_spans(
        envelopes in prop::collection::vec(arb_paste_envelope(), 1..=3),
        seps in prop::collection::vec(prop::sample::select(vec!["", "\n", "\n\n"]), 3),
        trailing_sep in prop::sample::select(vec!["", "\n", "\n\n"]),
        body in arb_clean_body(),
        mode in arb_reply_mode(),
        paused_mask in arb_paused_mask(),
        include_ambiguous_all in any::<bool>(),
        allow_all in any::<bool>(),
        exclude_idx in prop::option::of(0usize..6),
    ) {
        let members = roster(include_ambiguous_all);
        let is_paused = is_paused_fn(&members, &paused_mask);
        let exclude = exclude_idx.map(|i| members[i].seat_id.as_str());

        let mut prefix = String::new();
        for (i, env) in envelopes.iter().enumerate() {
            if i > 0 {
                prefix.push_str(seps[i % seps.len()]);
            }
            prefix.push_str(env);
        }
        prefix.push_str(trailing_sep);
        let wrapped = format!("{prefix}{body}");
        let offset = utf16_len(&prefix);

        let mut expected = resolve_user_audience(&body, &mode, &members, &is_paused);
        for inv in &mut expected.invalid {
            inv.start += offset;
            inv.end += offset;
        }
        let actual = resolve_user_audience(&wrapped, &mode, &members, &is_paused);
        prop_assert_eq!(actual, expected);

        let expected_spans: Vec<_> = scan_mention_spans(&body, &members, allow_all, exclude)
            .into_iter()
            .map(|span| shift_span(span, offset))
            .collect();
        let actual_spans = scan_mention_spans(&wrapped, &members, allow_all, exclude);
        prop_assert_eq!(actual_spans, expected_spans);
    }

    #[test]
    fn trailing_paste_wrapper_does_not_alter_audience_or_spans(
        body in arb_trailing_safe_body(),
        envelope in arb_paste_envelope(),
        mode in arb_reply_mode(),
        paused_mask in arb_paused_mask(),
        include_ambiguous_all in any::<bool>(),
        allow_all in any::<bool>(),
    ) {
        let members = roster(include_ambiguous_all);
        let is_paused = is_paused_fn(&members, &paused_mask);

        let wrapped = format!("{body}\n\n{envelope}");
        let plain = resolve_user_audience(&body, &mode, &members, &is_paused);
        let with_paste = resolve_user_audience(&wrapped, &mode, &members, &is_paused);
        prop_assert_eq!(with_paste, plain);

        let plain_spans = scan_mention_spans(&body, &members, allow_all, None);
        let wrapped_spans = scan_mention_spans(&wrapped, &members, allow_all, None);
        prop_assert_eq!(wrapped_spans, plain_spans);
    }
}
