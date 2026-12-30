//! Secret redaction for external runtime command presentation, approval cards, and persisted
//! session JSONL items. Never alters commands sent to child processes for execution.

use std::borrow::Cow;

use serde_json::{Map, Value, json};
use tiechui_protocol::{ApprovalRequest, KnownItem};

use crate::backend::ScopedKnownItem;

const REDACTED: &str = "[REDACTED_SECRET]";
const REDACTED_BEARER: &str = "Bearer [REDACTED_SECRET]";
const COMMAND_KEYS: &[&str] = &["command", "CommandLine", "command_line", "commandLine"];
const SK_TYPED_PREFIXES: &[&str] = &["ant-", "proj-", "svcacct-", "admin-"];
const ASSIGNMENT_KEYS: &[&[u8]] = &[
    b"api_key",
    b"api-key",
    b"apikey",
    b"token",
    b"secret",
    b"password",
];
const EXTRA_WORD_CHARS: &[char] = &[
    '_', '\u{200C}', '\u{200D}', '\u{203F}', '\u{2040}', '\u{2054}', '\u{FE33}', '\u{FE34}',
    '\u{FE4D}', '\u{FE4E}', '\u{FE4F}', '\u{FF3F}',
];

/// Redacts recognized credentials and secret assignments from a command string.
pub(crate) fn redact_command(text: &str) -> String {
    let step = replace_all(text, match_bearer);
    let step = replace_all(&step, match_sk_key);
    let step = replace_all(&step, match_aws_id);
    let step = replace_all(&step, match_github_token);
    replace_all(&step, match_assignment).into_owned()
}

fn is_command_tool(name: &str) -> bool {
    name.eq_ignore_ascii_case("bash") || name == "run_command"
}

pub(crate) fn redact_command_map(map: &mut Map<String, Value>) {
    for key in COMMAND_KEYS {
        if let Some(raw) = map.get(*key).and_then(Value::as_str) {
            let redacted = redact_command(raw);
            map.insert((*key).to_owned(), json!(redacted));
        }
    }
}

pub(crate) fn redact_command_args(arguments: &mut Value) {
    if let Value::Object(map) = arguments {
        redact_command_map(map);
    }
}

pub(crate) fn redact_known_item(item: &mut KnownItem) {
    if let KnownItem::ToolCall {
        name, arguments, ..
    } = item
        && is_command_tool(name)
    {
        redact_command_args(arguments);
    }
}

pub(crate) fn redact_scoped_item(item: &mut ScopedKnownItem) {
    if let ScopedKnownItem::ToolCall {
        name, arguments, ..
    } = item
        && is_command_tool(name)
    {
        redact_command_args(arguments);
    }
}

pub(crate) fn redact_approval_request(request: &mut ApprovalRequest) {
    let ApprovalRequest::Permission {
        tool,
        arguments,
        surface,
        values,
        session_patterns,
        reason,
        ..
    } = request
    else {
        return;
    };
    if is_command_tool(tool) || matches!(surface.as_str(), "command" | "bash") {
        redact_command_args(arguments);
        redact_strings(values);
        redact_strings(session_patterns);
        if let Some(text) = reason.as_mut() {
            *text = redact_command(text);
        }
    }
}

fn redact_strings(items: &mut [String]) {
    for item in items {
        *item = redact_command(item);
    }
}

fn replace_all<'a>(
    text: &'a str,
    mut try_match: impl FnMut(&str, usize) -> Option<(usize, usize, &'static str)>,
) -> Cow<'a, str> {
    let mut out = String::new();
    let mut copied = 0;
    let mut index = 0;
    while index < text.len() {
        if let Some((replace_start, end, replacement)) = try_match(text, index) {
            out.push_str(&text[copied..replace_start]);
            out.push_str(replacement);
            copied = end;
            index = end;
        } else {
            index += next_char_len(text, index);
        }
    }
    if copied == 0 {
        Cow::Borrowed(text)
    } else {
        out.push_str(&text[copied..]);
        Cow::Owned(out)
    }
}

fn next_char_len(text: &str, index: usize) -> usize {
    text[index..].chars().next().map_or(1, char::len_utf8)
}

fn is_word_char(c: char) -> bool {
    c.is_alphanumeric() || EXTRA_WORD_CHARS.contains(&c)
}

fn prev_is_word(text: &str, index: usize) -> bool {
    text[..index].chars().next_back().is_some_and(is_word_char)
}

fn next_is_word(text: &str, index: usize) -> bool {
    text[index..].chars().next().is_some_and(is_word_char)
}

fn prev_blocks_sk_prefix(text: &str, index: usize) -> bool {
    text[..index]
        .chars()
        .next_back()
        .is_some_and(|c| c.is_ascii_alphanumeric() || c == '-')
}

fn starts_with_ascii_ci(bytes: &[u8], index: usize, prefix: &[u8]) -> bool {
    bytes
        .get(index..index + prefix.len())
        .is_some_and(|slice| slice.eq_ignore_ascii_case(prefix))
}

fn take_while_bytes(bytes: &[u8], mut cursor: usize, pred: fn(u8) -> bool) -> usize {
    while cursor < bytes.len() && pred(bytes[cursor]) {
        cursor += 1;
    }
    cursor
}

fn is_horizontal_space(b: u8) -> bool {
    b == b' ' || b == b'\t'
}

fn is_bearer_token_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b"._~+/-".contains(&b)
}

fn is_sk_typed_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b"_-".contains(&b)
}

fn is_github_fine_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

fn match_bearer(text: &str, index: usize) -> Option<(usize, usize, &'static str)> {
    let bytes = text.as_bytes();
    if prev_is_word(text, index) || !starts_with_ascii_ci(bytes, index, b"bearer") {
        return None;
    }
    let ws_end = take_while_bytes(bytes, index + 6, is_horizontal_space);
    if ws_end == index + 6 {
        return None;
    }
    let tok_end = take_while_bytes(bytes, ws_end, is_bearer_token_byte);
    if tok_end - ws_end < 16 {
        return None;
    }
    let end = take_while_bytes(bytes, tok_end, |b| b == b'=');
    Some((index, end, REDACTED_BEARER))
}

fn match_sk_typed(text: &str, index: usize) -> Option<usize> {
    if prev_blocks_sk_prefix(text, index) {
        return None;
    }
    let rest = &text[index + 3..];
    let prefix = SK_TYPED_PREFIXES.iter().find(|p| rest.starts_with(**p))?;
    let body_start = index + 3 + prefix.len();
    let end = take_while_bytes(text.as_bytes(), body_start, is_sk_typed_byte);
    (end - body_start >= 20).then_some(end)
}

fn match_sk_key(text: &str, index: usize) -> Option<(usize, usize, &'static str)> {
    if !text[index..].starts_with("sk-") {
        return None;
    }
    if let Some(end) = match_sk_typed(text, index) {
        return Some((index, end, REDACTED));
    }
    let body_start = index + 3;
    let end = take_while_bytes(text.as_bytes(), body_start, |b| b.is_ascii_alphanumeric());
    (end - body_start >= 20).then_some((index, end, REDACTED))
}

fn match_aws_id(text: &str, index: usize) -> Option<(usize, usize, &'static str)> {
    let rest = &text[index..];
    let has_prefix = rest.starts_with("AKIA") || rest.starts_with("ASIA");
    if prev_is_word(text, index) || !has_prefix || rest.len() < 20 {
        return None;
    }
    let payload = &rest.as_bytes()[4..20];
    let valid = payload
        .iter()
        .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit());
    (valid && !next_is_word(text, index + 20)).then_some((index, index + 20, REDACTED))
}

fn match_github_classic(text: &str, index: usize) -> Option<usize> {
    let bytes = text.as_bytes();
    let kind = *bytes.get(index + 2)?;
    if !bytes[index..].starts_with(b"gh")
        || !b"pousr".contains(&kind)
        || bytes.get(index + 3) != Some(&b'_')
    {
        return None;
    }
    let body = index + 4;
    let end = take_while_bytes(bytes, body, |b| b.is_ascii_alphanumeric());
    (end - body >= 36 && !next_is_word(text, end)).then_some(end)
}

fn match_github_fine(text: &str, index: usize) -> Option<usize> {
    if !text[index..].starts_with("github_pat_") {
        return None;
    }
    let body = index + "github_pat_".len();
    let end = take_while_bytes(text.as_bytes(), body, is_github_fine_byte);
    (end - body >= 22 && !next_is_word(text, end)).then_some(end)
}

fn match_github_token(text: &str, index: usize) -> Option<(usize, usize, &'static str)> {
    if prev_is_word(text, index) {
        return None;
    }
    let end = match_github_classic(text, index).or_else(|| match_github_fine(text, index))?;
    Some((index, end, REDACTED))
}

fn match_assignment_key(text: &str, index: usize) -> Option<usize> {
    let bytes = text.as_bytes();
    let key = ASSIGNMENT_KEYS
        .iter()
        .find(|k| starts_with_ascii_ci(bytes, index, k))?;
    let end = index + key.len();
    (!next_is_word(text, end)).then_some(end)
}

fn skip_whitespace(text: &str, mut index: usize) -> usize {
    while let Some(c) = text[index..].chars().next() {
        if !c.is_whitespace() {
            break;
        }
        index += c.len_utf8();
    }
    index
}

fn scan_assignment_value(text: &str, start: usize) -> Option<usize> {
    let mut end = start;
    let mut chars = 0usize;
    for c in text[start..].chars() {
        if c.is_whitespace() || c == '"' || c == '\'' {
            break;
        }
        end += c.len_utf8();
        chars += 1;
    }
    (chars >= 8).then_some(end)
}

fn match_assignment(text: &str, index: usize) -> Option<(usize, usize, &'static str)> {
    if prev_is_word(text, index) {
        return None;
    }
    let after_key = match_assignment_key(text, index)?;
    let sep = skip_whitespace(text, after_key);
    let sep_byte = *text.as_bytes().get(sep)?;
    if sep_byte != b':' && sep_byte != b'=' {
        return None;
    }
    let mut val_start = skip_whitespace(text, sep + 1);
    if matches!(text.as_bytes().get(val_start), Some(b'"' | b'\'')) {
        val_start += 1;
    }
    let val_end = scan_assignment_value(text, val_start)?;
    Some((val_start, val_end, REDACTED))
}

#[cfg(test)]
mod tests {
    use super::*;

    const PAYLOAD: &str = "AbCdEfGhIjKlMnOpQrSt_012345-6789";

    #[test]
    fn redacts_sk_keys_and_leaves_lookalikes_alone() {
        for kind in ["proj", "ant-api03", "svcacct", "admin"] {
            let key = ["sk", kind, PAYLOAD].join("-");
            assert_eq!(
                redact_command(&format!("OPENAI_API_KEY=\"{key}\" node run.js")),
                "OPENAI_API_KEY=\"[REDACTED_SECRET]\" node run.js"
            );
        }
        let legacy = ["sk", "AbCdEfGhIjKlMnOpQrSt0123456789"].join("-");
        for before in ["echo ", "curl -u", "echo my-"] {
            assert_eq!(
                redact_command(&format!("{before}{legacy}")),
                format!("{before}[REDACTED_SECRET]")
            );
        }
        for safe in [
            "cat disk-project-management-tool-2026.md",
            "echo sk-proj-short",
        ] {
            assert_eq!(redact_command(safe), safe);
        }
    }

    #[test]
    fn redacts_aws_access_key_ids_on_word_boundaries_only() {
        for prefix in ["AKIA", "ASIA"] {
            let key = [prefix, "0123456789ABCDEF"].join("");
            assert_eq!(
                redact_command(&format!("AWS_ACCESS_KEY_ID={key} aws s3 ls")),
                "AWS_ACCESS_KEY_ID=[REDACTED_SECRET] aws s3 ls"
            );
            let prefixed = format!("echo MY{key}");
            assert_eq!(redact_command(&prefixed), prefixed);
            let suffixed = format!("echo {key}X");
            assert_eq!(redact_command(&suffixed), suffixed);
        }
    }

    #[test]
    fn redacts_github_personal_access_tokens_without_touching_lookalikes() {
        for kind in ["ghp", "gho", "ghu", "ghs", "ghr"] {
            let classic = [kind, "a1B2c3D4e5F6g7H8i9J0k1L2m3N4o5P6q7R8"].join("_");
            assert_eq!(
                redact_command(&format!("GITHUB_TOKEN={classic} gh pr list")),
                "GITHUB_TOKEN=[REDACTED_SECRET] gh pr list"
            );
            assert_eq!(
                redact_command(&format!(
                    "git clone https://{classic}@github.com/org/repo.git"
                )),
                "git clone https://[REDACTED_SECRET]@github.com/org/repo.git"
            );
            let glued = format!("echo my{classic}");
            assert_eq!(redact_command(&glued), glued);
        }
        let fine = ["github", "pat", "11ABCDEFG0123456789", "examplevalue"].join("_");
        assert_eq!(
            redact_command(&format!("GH_TOKEN={fine} gh api /user")),
            "GH_TOKEN=[REDACTED_SECRET] gh api /user"
        );
        let short = "echo ghp_short123 github_pat_short";
        assert_eq!(redact_command(short), short);
    }

    #[test]
    fn redacts_bearer_tokens_and_secret_assignments_idempotently() {
        let cmd = concat!(
            "curl -H \"Authorization: bearer abcDEF0123456789+/==\" ",
            "--api-key=supersecret123 ",
            "api_key: 'quoted_secret_1' ",
            "token=\"tok_value_99\" ",
            "secret = mysecretval ",
            "password=pw_long_enough ",
            "token=short"
        );
        let expected = concat!(
            "curl -H \"Authorization: Bearer [REDACTED_SECRET]\" ",
            "--api-key=[REDACTED_SECRET] ",
            "api_key: '[REDACTED_SECRET]' ",
            "token=\"[REDACTED_SECRET]\" ",
            "secret = [REDACTED_SECRET] ",
            "password=[REDACTED_SECRET] ",
            "token=short"
        );
        let once = redact_command(cmd);
        assert_eq!(once, expected);
        assert_eq!(redact_command(&once), expected);
        assert_eq!(
            redact_command("echo mybearer abcDEF0123456789"),
            "echo mybearer abcDEF0123456789"
        );
        assert_eq!(
            redact_command("echo 中文 token=12345678 完成"),
            "echo 中文 token=[REDACTED_SECRET] 完成"
        );
    }
}
