#![allow(clippy::unwrap_used)]

use tiechui_tools::output::{
    FallbackCodec, FallbackDecoder, MAX_HELD_LINE_BYTES, OutputAccumulator, STRUCTURED_MAX_BYTES,
};

fn decode_mock_gbk(bytes: &[u8]) -> Option<String> {
    let mut out = String::new();
    let mut i = 0;
    while i < bytes.len() {
        let byte = bytes[i];
        if byte < 0x80 {
            out.push(byte as char);
            i += 1;
            continue;
        }
        if i + 1 < bytes.len() {
            let ch = match [byte, bytes[i + 1]] {
                [0xc4, 0xe3] => Some('你'),
                [0xba, 0xc3] => Some('好'),
                [0xca, 0xc0] => Some('世'),
                [0xbd, 0xe7] => Some('界'),
                [0xe4, 0xb8] => Some('涓'),
                [0xb5, 0xce] => Some('滴'),
                [0x81, 0x41] => Some('丂'),
                [0xad, 0xe6] => Some('误'),
                [0x96, 0x87] => Some('枃'),
                [0xb5, 0xc2] => Some('德'),
                [0xa1, 0xc2] => Some('　'),
                [0xc2, 0x41] => Some('藶'),
                _ => None,
            };
            if let Some(ch) = ch {
                out.push(ch);
                i += 2;
                continue;
            }
        }
        out.push('\u{fffd}');
        i += 1;
    }
    Some(out)
}

fn mock_gbk_codec() -> FallbackCodec {
    FallbackCodec::new(decode_mock_gbk, Some(|byte| (0x81..=0xfe).contains(&byte)))
}

#[test]
fn fallback_decoder_arbitrates_mixed_utf8_and_gbk_lines() {
    let mut input = Vec::new();
    input.extend_from_slice("中文🐈\n".as_bytes());
    input.extend_from_slice(b"msg: \xc4\xe3\xba\xc3\r\n");
    input.extend_from_slice("铁锤\r\n".as_bytes());
    input.extend_from_slice(b"\xca\xc0\xbd\xe7\n");
    input.extend_from_slice(b"\x81A\n");

    let mut decoder = FallbackDecoder::with_fallback(Some(mock_gbk_codec()));
    let mut out = decoder.push(&input);
    out.push_str(&decoder.finish());
    assert_eq!(out, "中文🐈\nmsg: 你好\r\n铁锤\r\n世界\n丂\n");

    let mut streamed = FallbackDecoder::with_fallback(Some(mock_gbk_codec()));
    let mut out_streamed = String::new();
    for &byte in &input {
        out_streamed.push_str(&streamed.push(&[byte]));
    }
    out_streamed.push_str(&streamed.finish());
    assert_eq!(out_streamed, "中文🐈\nmsg: 你好\r\n铁锤\r\n世界\n丂\n");
}

#[test]
fn fallback_decoder_handles_partial_multibyte_splits_bom_and_lossy_fallback() {
    let bom_text = "\u{feff}铁锤🐈\n\u{feff}第二行\n";
    for split in 0..=bom_text.len() {
        let mut decoder = FallbackDecoder::with_fallback(Some(mock_gbk_codec()));
        let mut out = decoder.push(b"");
        out.push_str(&decoder.push(&bom_text.as_bytes()[..split]));
        out.push_str(&decoder.push(&bom_text.as_bytes()[split..]));
        out.push_str(&decoder.finish());
        assert_eq!(out, "铁锤🐈\n\u{feff}第二行\n", "split={split}");
    }

    let mut decoder = FallbackDecoder::with_fallback(Some(mock_gbk_codec()));
    let mut out = decoder.push(b"\n\xef\xbb\xbfsecond\n");
    out.push_str(&decoder.finish());
    assert_eq!(out, "\n\u{feff}second\n");

    assert_eq!(std::str::from_utf8(b"\xe4\xb8\xb5"), Ok("丵"));
    let mut decoder = FallbackDecoder::with_fallback(Some(mock_gbk_codec()));
    let first = decoder.push(b"\xe4\xb8\xb5");
    assert!(first.is_empty());
    let second = decoder.push(b"\xce\n");
    let rest = decoder.finish();
    assert_eq!(format!("{first}{second}{rest}"), "涓滴\n");

    let mut failing = FallbackDecoder::with_fallback(Some(FallbackCodec::new(|_| None, None)));
    let mut out = String::new();
    for &byte in b"a\xff\xf0\x9f\x90\x88\xe2\x82" {
        out.push_str(&failing.push(&[byte]));
    }
    out.push_str(&failing.finish());
    assert_eq!(out, "a\u{fffd}🐈\u{fffd}");
}

#[test]
fn fallback_decoder_flushes_unterminated_lines_over_8kib_without_breaking_chars() {
    assert_eq!(MAX_HELD_LINE_BYTES, 8 * 1024);

    let mut ascii = FallbackDecoder::with_fallback(Some(mock_gbk_codec()));
    assert_eq!(ascii.push(b"ready"), "ready");
    assert_eq!(ascii.pending_bytes(), 0);

    let mut utf8_bytes = "中".repeat(2731).into_bytes();
    utf8_bytes.extend_from_slice(&"中".as_bytes()[..2]);
    let mut decoder = FallbackDecoder::with_fallback(Some(mock_gbk_codec()));
    let flushed = decoder.push(&utf8_bytes);
    assert_eq!(flushed, "中".repeat(2730));
    assert_eq!(decoder.pending_bytes(), 5);
    let tail = decoder.push(&"中".as_bytes()[2..]);
    let end = decoder.finish();
    assert_eq!(format!("{flushed}{tail}{end}"), "中".repeat(2732));

    let emoji_line = "🐈".repeat(2500);
    let mut decoder = FallbackDecoder::with_fallback(Some(mock_gbk_codec()));
    let mut streamed = String::new();
    let mut saw_early_flush = false;
    for chunk in emoji_line.as_bytes().chunks(17) {
        let piece = decoder.push(chunk);
        if !piece.is_empty() {
            saw_early_flush = true;
        }
        streamed.push_str(&piece);
    }
    assert!(saw_early_flush, "expected flush once buffer exceeded 8 KiB");
    streamed.push_str(&decoder.finish());
    assert_eq!(streamed, emoji_line);

    let mut gbk_bytes = Vec::from(&b"\xef\xbb\xbf"[..]);
    gbk_bytes.extend_from_slice(&b"\xc4\xe3\xba\xc3".repeat(2048));
    gbk_bytes.push(0xc4);
    let mut decoder = FallbackDecoder::with_fallback(Some(mock_gbk_codec()));
    let flushed = decoder.push(&gbk_bytes);
    assert_eq!(flushed, "你好".repeat(2048));
    assert_eq!(decoder.pending_bytes(), 1);
    let tail = decoder.push(b"\xe3");
    let end = decoder.finish();
    assert_eq!(
        format!("{flushed}{tail}{end}"),
        format!("{}你", "你好".repeat(2048))
    );
}

#[test]
fn output_accumulator_streaming_and_full_output_share_fallback_decoding_contract() {
    let mut raw = Vec::new();
    raw.extend_from_slice(b"\xef\xbb\xbf");
    raw.extend_from_slice("铁锤🐈\n".as_bytes());
    raw.extend_from_slice(b"\xc4\xe3\xba\xc3\n");
    raw.extend_from_slice(b"\xef\xbb\xbf");
    raw.extend_from_slice("中文\n".as_bytes());

    let mut acc = OutputAccumulator::with_fallback(Some(mock_gbk_codec()));
    for chunk in raw.chunks(3) {
        acc.append(chunk).unwrap();
    }
    acc.finish().unwrap();
    let expected = "铁锤🐈\n你好\n\u{feff}中文\n";
    assert_eq!(acc.snapshot().truncation.content, expected);
    assert_eq!(
        acc.full_output(STRUCTURED_MAX_BYTES).unwrap(),
        (expected.into(), false)
    );

    let line_gbk = b"\xc4\xe3\xba\xc3\n";
    let line_utf8 = "中文🐈\n".as_bytes();
    let mut spilled = OutputAccumulator::with_fallback(Some(mock_gbk_codec()));
    spilled.append(b"\xef\xbb\xbf").unwrap();
    for i in 0..8000 {
        if i % 2 == 0 {
            spilled.append(line_gbk).unwrap();
        } else {
            spilled.append(line_utf8).unwrap();
        }
    }
    spilled.finish().unwrap();
    let snap = spilled.snapshot();
    assert!(snap.truncation.truncated);
    assert!(snap.truncation.content.contains("你好\n中文🐈"));
    let (full, truncated) = spilled.full_output(STRUCTURED_MAX_BYTES).unwrap();
    assert!(!truncated);
    assert!(full.starts_with("你好\n中文🐈\n"));
    assert!(!full.starts_with('\u{feff}'));
    let (capped, truncated_cap) = spilled.full_output(1024).unwrap();
    assert!(truncated_cap);
    assert!(capped.starts_with("你好\n中文🐈\n"));
    assert!(capped.contains("[... "));
    assert!(capped.ends_with("你好\n中文🐈\n"));
    drop(spilled);
    std::fs::remove_file(snap.full_output_path.unwrap()).unwrap();
}

#[test]
fn ambiguous_over_8kib_gbk_line_is_chunk_invariant_and_matches_full_output() {
    let mut line = Vec::with_capacity(8195);
    for _ in 0..4095 {
        line.extend_from_slice(&[0xc2, 0xa1]);
    }
    line.extend_from_slice(&[0xe4, 0xb8, 0xb5, 0xce, b'\n']);
    assert_eq!(line.len(), 8195);

    let decode_with_splits = |splits: &[usize]| -> String {
        let mut decoder = FallbackDecoder::with_fallback(Some(mock_gbk_codec()));
        let mut out = String::new();
        let mut start = 0;
        for &end in splits {
            out.push_str(&decoder.push(&line[start..end]));
            start = end;
        }
        out.push_str(&decoder.push(&line[start..]));
        out.push_str(&decoder.finish());
        out
    };

    let whole = decode_with_splits(&[]);
    assert!(
        whole.ends_with("涓滴\n"),
        "expected GBK tail '涓滴\\n', got suffix {:?}",
        &whole[whole.len().saturating_sub(24)..]
    );
    assert_eq!(decode_with_splits(&[8193]), whole, "8193+2 split");
    assert_eq!(decode_with_splits(&[8192]), whole, "8192+3 split");
    assert_eq!(decode_with_splits(&[8190, 8193]), whole, "8190+3+2 split");
    assert_eq!(
        decode_with_splits(&[4096, 8193]),
        whole,
        "4096+4097+2 split"
    );

    let mut byte_by_byte = FallbackDecoder::with_fallback(Some(mock_gbk_codec()));
    let mut out_1 = String::new();
    for &b in &line {
        out_1.push_str(&byte_by_byte.push(&[b]));
    }
    out_1.push_str(&byte_by_byte.finish());
    assert_eq!(out_1, whole, "1-byte chunks");

    let mut acc = OutputAccumulator::with_fallback(Some(mock_gbk_codec()));
    acc.append(&line[..8193]).unwrap();
    acc.append(&line[8193..]).unwrap();
    acc.finish().unwrap();
    assert_eq!(acc.snapshot().truncation.content, whole);
    assert_eq!(
        acc.full_output(STRUCTURED_MAX_BYTES).unwrap(),
        (whole, false)
    );
}

#[test]
fn structured_truncation_tail_preserves_dbcs_lead_and_trail_boundaries() {
    for (pair, expected_char, label) in [
        ([0x81u8, 0x41u8], '丂', "trail-byte-0x41"),
        ([0xadu8, 0xe6u8], '误', "lead-byte-0xad"),
    ] {
        let mut raw = Vec::with_capacity(60_000);
        for _ in 0..30_000 {
            raw.extend_from_slice(&pair);
        }
        let mut acc = OutputAccumulator::with_fallback(Some(mock_gbk_codec()));
        acc.append(&raw).unwrap();
        acc.finish().unwrap();
        let spill_path = acc.snapshot().full_output_path.unwrap();

        for max_bytes in [1000usize, 1001, 1002, 1003, 1004, 1005] {
            let (text, truncated) = acc.full_output(max_bytes).unwrap();
            assert!(truncated, "{label} max_bytes={max_bytes}");
            let (head, rest) = text.split_once("\n\n[... ").unwrap();
            let (omitted_str, tail) = rest.split_once(" bytes omitted ...]\n\n").unwrap();
            let omitted: usize = omitted_str.parse().unwrap();
            assert_eq!(
                head.len() + omitted + tail.len(),
                acc.total_bytes(),
                "{label} max_bytes={max_bytes}: omitted bytes must use decoded UTF-8 byte units"
            );
            assert!(!head.is_empty(), "{label} max_bytes={max_bytes}");
            assert!(!tail.is_empty(), "{label} max_bytes={max_bytes}");
            assert!(
                head.chars().all(|c| c == expected_char),
                "{label} max_bytes={max_bytes}: corrupted head {head:?}"
            );
            assert!(
                tail.chars().all(|c| c == expected_char),
                "{label} max_bytes={max_bytes}: corrupted tail {tail:?}"
            );
            assert!(
                !tail.contains('A') && !tail.contains('\u{fffd}'),
                "{label} max_bytes={max_bytes}: unexpected char in tail {tail:?}"
            );
        }

        drop(acc);
        std::fs::remove_file(spill_path).unwrap();
    }
}

#[test]
fn ambiguous_over_8kib_gbk_line_without_joint_boundary_preserves_cp936_alignment() {
    let mut line = Vec::with_capacity(8194);
    line.extend_from_slice(&[0xe4, 0xb8, 0xb5]);
    for _ in 0..4094 {
        line.extend_from_slice(&[0xc2, 0xa1]);
    }
    line.extend_from_slice(&[0xc2, 0x41, b'\n']);
    assert_eq!(line.len(), 8194);

    let decode_with_splits = |splits: &[usize]| -> String {
        let mut decoder = FallbackDecoder::with_fallback(Some(mock_gbk_codec()));
        let mut out = String::new();
        let mut start = 0;
        for &end in splits {
            out.push_str(&decoder.push(&line[start..end]));
            start = end;
        }
        out.push_str(&decoder.push(&line[start..]));
        out.push_str(&decoder.finish());
        out
    };

    let whole = decode_with_splits(&[]);
    assert!(
        whole.starts_with("涓德"),
        "expected CP936 prefix '涓德', got {:?}",
        whole.chars().take(6).collect::<String>()
    );
    assert!(
        whole.ends_with("　A\n"),
        "expected CP936 suffix '　A\\n', got {:?}",
        whole.chars().rev().take(6).collect::<String>()
    );
    assert!(!whole.contains('藶'));

    for splits in [
        &[8190usize][..],
        &[8191][..],
        &[8192][..],
        &[8193][..],
        &[4096, 8192][..],
    ] {
        assert_eq!(decode_with_splits(splits), whole, "splits={splits:?}");
    }

    let mut byte_by_byte = FallbackDecoder::with_fallback(Some(mock_gbk_codec()));
    let mut out_1 = String::new();
    for &b in &line {
        out_1.push_str(&byte_by_byte.push(&[b]));
    }
    out_1.push_str(&byte_by_byte.finish());
    assert_eq!(out_1, whole, "1-byte chunks");

    let mut acc = OutputAccumulator::with_fallback(Some(mock_gbk_codec()));
    acc.append(&line[..8191]).unwrap();
    acc.append(&line[8191..]).unwrap();
    acc.finish().unwrap();
    assert_eq!(acc.snapshot().truncation.content, whole);
    assert_eq!(
        acc.full_output(STRUCTURED_MAX_BYTES).unwrap(),
        (whole, false)
    );
}

#[test]
fn large_spilled_full_output_uses_incremental_head_tail_without_rereading_log() {
    let chunk = [0x81u8, 0x41u8].repeat(16 * 1024);
    let mut acc = OutputAccumulator::with_fallback(Some(mock_gbk_codec()));
    for _ in 0..40 {
        acc.append(&chunk).unwrap();
    }
    acc.finish().unwrap();
    let spill_path = acc.snapshot().full_output_path.unwrap();
    // Delete the spill file to prove `full_output` serves directly from incremental decoded windows.
    std::fs::remove_file(&spill_path).unwrap();

    assert_eq!(acc.total_bytes(), 40 * 16 * 1024 * 3);
    let (structured, truncated) = acc.full_output(STRUCTURED_MAX_BYTES).unwrap();
    assert!(truncated);
    let (head, rest) = structured.split_once("\n\n[... ").unwrap();
    let (omitted_str, tail) = rest.split_once(" bytes omitted ...]\n\n").unwrap();
    let omitted: usize = omitted_str.parse().unwrap();
    assert_eq!(head.len() + omitted + tail.len(), acc.total_bytes());
    assert!(head.chars().all(|c| c == '丂'));
    assert!(tail.chars().all(|c| c == '丂'));
    assert!(!tail.contains('A'));

    let (small, truncated_small) = acc.full_output(1000).unwrap();
    assert!(truncated_small);
    let (s_head, s_rest) = small.split_once("\n\n[... ").unwrap();
    let (s_omitted_str, s_tail) = s_rest.split_once(" bytes omitted ...]\n\n").unwrap();
    let s_omitted: usize = s_omitted_str.parse().unwrap();
    assert_eq!(s_head.len(), 498);
    assert_eq!(s_tail.len(), 498);
    assert_eq!(s_head.len() + s_omitted + s_tail.len(), acc.total_bytes());
}
