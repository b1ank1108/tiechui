//! OSC 52 clipboard requests, with a UTF-8 payload budget and multiplexer passthrough.

use base64::{Engine, engine::general_purpose::STANDARD};

use crate::capabilities::Osc52Target;

const MAX_RAW_BYTES: usize = 100_000;
// GNU screen buffers each DCS string; keep chunks below its 256-byte limit.
const SCREEN_DCS_CHUNK: usize = 252;

/// Returns the terminal bytes, or `None` when the text exceeds 100,000 UTF-8 bytes.
pub fn encode(text: &str, target: Osc52Target) -> Option<String> {
    if text.len() > MAX_RAW_BYTES {
        return None;
    }
    let encoded = STANDARD.encode(text);
    match target {
        Osc52Target::Direct => Some(format!("\x1b]52;c;{encoded}\x1b\\")),
        Osc52Target::Tmux => {
            let plain = format!("\x1b]52;c;{encoded}\x1b\\");
            Some(format!(
                "{plain}\x1bPtmux;{}\x1b\\",
                plain.replace('\x1b', "\x1b\x1b")
            ))
        }
        Osc52Target::Screen => Some(encode_screen_dcs(&encoded)),
    }
}

fn encode_screen_dcs(base64_payload: &str) -> String {
    // BEL avoids an embedded ST (`\x1b\\`) ending GNU screen's DCS wrapper early.
    let osc = format!("\x1b]52;c;{base64_payload}\x07");
    let mut wrapped = String::new();
    for start in (0..osc.len()).step_by(SCREEN_DCS_CHUNK) {
        let end = (start + SCREEN_DCS_CHUNK).min(osc.len());
        wrapped.push_str("\x1bP");
        wrapped.push_str(&osc[start..end]);
        wrapped.push_str("\x1b\\");
    }
    wrapped
}
