#![allow(clippy::unwrap_used)]

use base64::{Engine, engine::general_purpose::STANDARD};
use tiechui_tui::capabilities::Osc52Target;
use tiechui_tui::copy::encode;

fn decode(sequence: &str) -> String {
    let encoded = sequence
        .strip_prefix("\x1b]52;c;")
        .unwrap()
        .strip_suffix("\x1b\\")
        .unwrap();
    String::from_utf8(STANDARD.decode(encoded).unwrap()).unwrap()
}

fn decode_bel(sequence: &str) -> String {
    let encoded = sequence
        .strip_prefix("\x1b]52;c;")
        .unwrap()
        .strip_suffix('\x07')
        .unwrap();
    String::from_utf8(STANDARD.decode(encoded).unwrap()).unwrap()
}

#[test]
fn osc52_encodes_utf8_for_the_clipboard_with_st_termination() {
    let text = "  中文 e\u{301} 👩‍💻\nnext line";
    assert_eq!(decode(&encode(text, Osc52Target::Direct).unwrap()), text);
    assert_eq!(
        encode("hello", Osc52Target::Direct).unwrap(),
        "\x1b]52;c;aGVsbG8=\x1b\\"
    );
}

#[test]
fn tmux_sends_plain_then_dcs_with_each_inner_escape_doubled() {
    assert_eq!(
        encode("hello", Osc52Target::Tmux).unwrap(),
        "\x1b]52;c;aGVsbG8=\x1b\\\x1bPtmux;\x1b\x1b]52;c;aGVsbG8=\x1b\x1b\\\x1b\\"
    );
}

#[test]
fn gnu_screen_wraps_bel_osc52_in_bounded_dcs_chunks() {
    assert_eq!(
        encode("hello", Osc52Target::Screen).unwrap(),
        "\x1bP\x1b]52;c;aGVsbG8=\x07\x1b\\"
    );

    let text = "世界".repeat(500);
    let sequence = encode(&text, Osc52Target::Screen).unwrap();
    let body = sequence
        .strip_prefix("\x1bP")
        .unwrap()
        .strip_suffix("\x1b\\")
        .unwrap();
    let chunks: Vec<&str> = body.split("\x1b\\\x1bP").collect();
    assert!(
        chunks.len() > 1,
        "long screen payload must split into DCS chunks"
    );
    let mut forwarded = String::new();
    for chunk in chunks {
        assert!(
            chunk.len() < 256,
            "chunk exceeds screen DCS buffer: {}",
            chunk.len()
        );
        assert!(!chunk.contains("\x1b\\"), "inner chunk must not contain ST");
        forwarded.push_str(chunk);
    }
    assert_eq!(decode_bel(&forwarded), text);
}

#[test]
fn budget_counts_utf8_bytes_before_base64_and_never_truncates() {
    for target in [Osc52Target::Direct, Osc52Target::Tmux, Osc52Target::Screen] {
        for text in ["a".repeat(100_000), "界".repeat(33_333) + "a"] {
            let sequence = encode(&text, target).unwrap();
            match target {
                Osc52Target::Direct | Osc52Target::Tmux => {
                    let plain = sequence.split("\x1bPtmux;").next().unwrap();
                    assert_eq!(decode(plain), text);
                }
                Osc52Target::Screen => {
                    let body = sequence
                        .strip_prefix("\x1bP")
                        .unwrap()
                        .strip_suffix("\x1b\\")
                        .unwrap();
                    let forwarded: String = body.split("\x1b\\\x1bP").collect();
                    assert_eq!(decode_bel(&forwarded), text);
                }
            }
            assert!(encode(&(text + "a"), target).is_none());
        }
        assert!(encode(&"界".repeat(33_334), target).is_none());
    }
}
