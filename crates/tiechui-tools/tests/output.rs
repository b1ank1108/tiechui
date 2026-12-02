#![cfg(unix)]
#![allow(clippy::unwrap_used)]

use std::os::unix::fs::PermissionsExt;

use serde_json::Value;
use tiechui_tools::output::{
    DEFAULT_MAX_BYTES, DEFAULT_MAX_LINES, FallbackCodec, FallbackDecoder, MAX_HELD_LINE_BYTES,
    OutputAccumulator, Policy, STRUCTURED_MAX_BYTES, format_size, truncate,
};

#[test]
fn head_and_tail_match_fixtures() {
    let cases: Vec<Value> = serde_json::from_str(include_str!("fixtures/truncation.json")).unwrap();
    for case in cases {
        let policy = if case["policy"] == "head" {
            Policy::Head
        } else {
            Policy::Tail
        };
        let actual = truncate(
            case["text"].as_str().unwrap(),
            policy,
            case["maxLines"].as_u64().unwrap() as usize,
            case["maxBytes"].as_u64().unwrap() as usize,
        );
        assert_eq!(
            serde_json::to_value(actual).unwrap(),
            case["expected"],
            "{case}"
        );
    }
}

#[test]
fn notice_sizes_use_javascript_rounding() {
    assert_eq!(format_size(51456), "50.3KB");
    assert_eq!(format_size(1310720), "1.3MB");
}

#[test]
fn exact_limits_preserve_final_newline_and_count_no_phantom_line() {
    for text in [
        "a\n".repeat(DEFAULT_MAX_LINES),
        "x".repeat(DEFAULT_MAX_BYTES),
    ] {
        let mut output = OutputAccumulator::new();
        output.append(text.as_bytes()).unwrap();
        output.finish().unwrap();
        let snapshot = output.snapshot();
        assert!(!snapshot.truncation.truncated);
        assert_eq!(snapshot.truncation.content, text);
        assert!(snapshot.full_output_path.is_none());
        assert_eq!(
            output.full_output(STRUCTURED_MAX_BYTES).unwrap(),
            (text, false)
        );
    }
}

#[test]
fn streaming_decoder_handles_every_utf8_split_bom_and_invalid_sequences() {
    let text = "\u{feff}铁锤🐈\né\n";
    for split in 0..=text.len() {
        let mut output = OutputAccumulator::new();
        output.append(&text.as_bytes()[..split]).unwrap();
        output.append(&text.as_bytes()[split..]).unwrap();
        output.finish().unwrap();
        assert_eq!(output.snapshot().truncation.content, "铁锤🐈\né\n");
        assert_eq!(
            output.full_output(STRUCTURED_MAX_BYTES).unwrap().0,
            "铁锤🐈\né\n"
        );
    }
    let mut output = OutputAccumulator::new();
    for byte in b"a\xff\xf0\x9f\x90\x88\xe2\x82" {
        output.append(&[*byte]).unwrap();
    }
    output.finish().unwrap();
    assert_eq!(output.snapshot().truncation.content, "a�🐈�");
    assert_eq!(output.full_output(STRUCTURED_MAX_BYTES).unwrap().0, "a�🐈�");
    assert!(output.append(b"late").is_err());
    output.finish().unwrap();
}

#[test]
fn line_spill_is_private_complete_and_has_notice() {
    let text = "a\n".repeat(DEFAULT_MAX_LINES + 1);
    let mut output = OutputAccumulator::new();
    for chunk in text.as_bytes().chunks(31) {
        output.append(chunk).unwrap();
    }
    output.finish().unwrap();
    let snapshot = output.snapshot();
    let path = snapshot.full_output_path.as_ref().unwrap();
    assert_eq!(std::fs::read(path).unwrap(), text.as_bytes());
    assert_eq!(
        std::fs::metadata(path).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert_eq!(snapshot.truncation.total_lines, 2001);
    assert_eq!(snapshot.truncation.output_lines, 2000);
    assert_eq!(
        snapshot.text("(no output)"),
        format!(
            "{}\n\n[Showing lines 2-2001 of 2001. Full output: {}]",
            "a\n".repeat(1999) + "a",
            path.display()
        )
    );
    assert_eq!(
        output.full_output(STRUCTURED_MAX_BYTES).unwrap(),
        (text, false)
    );
    std::fs::remove_file(path).unwrap();
}

#[test]
fn byte_spill_notices_cover_complete_and_partial_lines() {
    for (text, notice, output_bytes) in [
        (
            format!("{}\nlast\n", "x".repeat(DEFAULT_MAX_BYTES)),
            "Showing lines 2-2 of 2 (50.0KB limit)".to_string(),
            4,
        ),
        (
            "🐈".repeat(DEFAULT_MAX_BYTES + 1),
            "Showing last 50.0KB of line 1 (line is 200.0KB)".to_string(),
            DEFAULT_MAX_BYTES,
        ),
    ] {
        let mut output = OutputAccumulator::new();
        for chunk in text.as_bytes().chunks(17) {
            output.append(chunk).unwrap();
        }
        output.finish().unwrap();
        let snapshot = output.snapshot();
        let path = snapshot.full_output_path.as_ref().unwrap();
        assert_eq!(snapshot.truncation.output_bytes, output_bytes);
        assert!(
            snapshot
                .text("")
                .ends_with(&format!("\n\n[{notice}. Full output: {}]", path.display()))
        );
        assert_eq!(std::fs::read(path).unwrap(), text.as_bytes());
        std::fs::remove_file(path).unwrap();
    }
}

#[test]
fn structured_output_keeps_head_tail_and_skips_split_codepoints() {
    let text = "🐈".repeat(STRUCTURED_MAX_BYTES / 4 + 2);
    let mut output = OutputAccumulator::new();
    output.append(text.as_bytes()).unwrap();
    output.finish().unwrap();
    let (full, truncated) = output.full_output(STRUCTURED_MAX_BYTES - 2).unwrap();
    assert!(truncated);
    assert_eq!(
        full,
        format!(
            "{}\n\n[... 10 bytes omitted ...]\n\n{}",
            "🐈".repeat(131071),
            "🐈".repeat(131071)
        )
    );
    let path = output.snapshot().full_output_path.unwrap();
    assert_eq!(std::fs::read(&path).unwrap(), text.as_bytes());
    std::fs::remove_file(path).unwrap();
}

#[test]
fn spill_preserves_invalid_bytes_and_decoded_totals() {
    let raw = vec![0xff; DEFAULT_MAX_BYTES / 3 + 1];
    let mut output = OutputAccumulator::new();
    output.append(&raw).unwrap();
    output.finish().unwrap();
    let snapshot = output.snapshot();
    assert_eq!(snapshot.truncation.total_bytes, raw.len() * 3);
    assert!(snapshot.truncation.last_line_partial);
    let path = snapshot.full_output_path.unwrap();
    assert_eq!(std::fs::read(&path).unwrap(), raw);
    std::fs::remove_file(path).unwrap();
}

fn is_gbk_lead(byte: u8) -> bool {
    (0x81..=0xfe).contains(&byte)
}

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

fn decode_always_fail(_: &[u8]) -> Option<String> {
    None
}

fn mock_gbk_codec() -> FallbackCodec {
    FallbackCodec::new(decode_mock_gbk, Some(is_gbk_lead))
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

    // GBK "涓滴\n" (E4 B8 B5 CE 0A) starts with E4 B8 B5, which is also valid UTF-8 "丵".
    let mut decoder = FallbackDecoder::with_fallback(Some(mock_gbk_codec()));
    let first = decoder.push(b"\xe4\xb8\xb5");
    assert!(first.is_empty());
    let second = decoder.push(b"\xce\n");
    let rest = decoder.finish();
    assert_eq!(format!("{first}{second}{rest}"), "涓滴\n");

    let mut failing =
        FallbackDecoder::with_fallback(Some(FallbackCodec::new(decode_always_fail, None)));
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
    assert_eq!(flushed, "中".repeat(2731));
    assert_eq!(decoder.pending_bytes(), 2);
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
    if let Some(path) = snap.full_output_path {
        std::fs::remove_file(path).unwrap();
    }
}
