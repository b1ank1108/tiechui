use std::io::Write;

use base64::Engine;
use tiechui_plugin_api::model::Content;
use tiechui_plugin_api::serde_json::{self, Map, Number, Value, json};
use tiechui_plugin_api::{ToolError, ToolOutput};

const MAX_JSON_EQ_DEPTH: usize = 64;

fn text(value: impl Into<String>) -> Content {
    Content::Text {
        text: value.into(),
        opaque: None,
    }
}

fn save(data: &[u8], suffix: &str) -> Result<String, ToolError> {
    let mut file = tempfile::Builder::new()
        .prefix("tiechui-mcp-")
        .suffix(suffix)
        .tempfile()?;
    file.write_all(data)?;
    let (_, path) = file.keep().map_err(|e| ToolError(e.to_string()))?;
    Ok(path.display().to_string())
}

fn string<'a>(value: &'a Value, key: &str) -> &'a str {
    value[key].as_str().unwrap_or_default()
}

fn block(server: &str, block: &Value, readable: bool) -> Result<Content, ToolError> {
    Ok(match string(block, "type") {
        "text" => text(string(block, "text")),
        "image" => Content::Image {
            data: string(block, "data").into(),
            mime_type: string(block, "mimeType").into(),
        },
        "audio" => text(format!("[audio {} omitted]", string(block, "mimeType"))),
        "resource_link" => {
            let mut details = Vec::new();
            if let Some(mime) = block["mimeType"].as_str() {
                details.push(mime.to_owned());
            }
            if let Some(size) = block["size"].as_u64() {
                details.push(tiechui_plugin_api::tools::output::format_size(
                    size as usize,
                ));
            }
            let details = if details.is_empty() {
                String::new()
            } else {
                format!(" ({})", details.join(", "))
            };
            let description = block["description"]
                .as_str()
                .filter(|s| !s.is_empty())
                .map_or(String::new(), |s| format!(": {s}"));
            let read = if readable {
                format!(". Read it with read_mcp_resource (server \"{server}\")")
            } else {
                String::new()
            };
            text(format!(
                "[Resource {} \"{}\"{details}{description}{}]",
                string(block, "uri"),
                block["title"].as_str().unwrap_or(string(block, "name")),
                read
            ))
        }
        "resource" => {
            let resource = &block["resource"];
            if let Some(value) = resource["text"].as_str() {
                text(value)
            } else {
                let mime = string(resource, "mimeType");
                let blob = string(resource, "blob");
                if mime.starts_with("image/") {
                    Content::Image {
                        data: blob.into(),
                        mime_type: mime.into(),
                    }
                } else {
                    let bytes = base64::engine::general_purpose::STANDARD
                        .decode(blob)
                        .map_err(|_| ToolError("Invalid base64 MCP resource".into()))?;
                    let mime = mime
                        .split(';')
                        .next()
                        .unwrap_or_default()
                        .trim()
                        .to_ascii_lowercase();
                    if mime.starts_with("text/")
                        || mime == "application/json"
                        || mime.ends_with("+json")
                        || mime.ends_with("+xml")
                    {
                        text(String::from_utf8_lossy(&bytes))
                    } else {
                        let uri = string(resource, "uri");
                        let suffix = uri
                            .rsplit_once('.')
                            .map(|(_, extension)| extension)
                            .filter(|s| {
                                !s.is_empty()
                                    && s.len() <= 8
                                    && s.chars().all(|c| c.is_ascii_alphanumeric())
                            })
                            .map_or(".bin".into(), |s| format!(".{s}"));
                        let location = match save(&bytes, &suffix) {
                            Ok(path) => format!("saved to {path}"),
                            Err(error) => format!("could not be saved: {error}"),
                        };
                        text(format!(
                            "[Binary resource {uri} ({}, {}) {location}]",
                            if mime.is_empty() {
                                "unknown type"
                            } else {
                                &mime
                            },
                            tiechui_plugin_api::tools::output::format_size(bytes.len())
                        ))
                    }
                }
            }
        }
        kind => text(format!("[unsupported MCP content {kind}]")),
    })
}

pub(super) fn limit(output: &mut ToolOutput) {
    let combined = output
        .content
        .iter()
        .filter_map(|c| match c {
            Content::Text { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n");
    if combined.len() <= 20 * 1024 {
        return;
    }
    let mut head = 10 * 1024;
    let mut tail = combined.len() - 10 * 1024;
    while !combined.is_char_boundary(head) {
        head -= 1;
    }
    while !combined.is_char_boundary(tail) {
        tail += 1;
    }
    let removed = combined[head..tail].chars().count();
    let location = match save(combined.as_bytes(), ".txt") {
        Ok(path) => {
            if let Some(details) = output.details.as_mut() {
                details["fullOutputPath"] = json!(path);
            }
            format!("[Full output: {path} (read it with offset/limit)]")
        }
        Err(error) => format!("[Could not save the full output: {error}]"),
    };
    output
        .content
        .retain(|c| matches!(c, Content::Image { .. }));
    output.content.insert(0, text(format!(
        "Warning: truncated output (original token count: {})\nTotal output lines: {}\n\n{}…{removed} chars truncated…{}\n\n{location}",
        combined.len().div_ceil(4), combined.lines().count(), &combined[..head], &combined[tail..]
    )));
}

pub(super) fn convert(
    server: &str,
    tool: &str,
    mut result: Value,
    readable: bool,
) -> Result<ToolOutput, ToolError> {
    if let Some(object) = result.as_object_mut() {
        object.remove("_meta");
    }
    let mut content = result["content"]
        .as_array()
        .map(|blocks| {
            blocks
                .iter()
                .map(|b| block(server, b, readable))
                .collect::<Result<Vec<_>, _>>()
        })
        .transpose()?
        .unwrap_or_default();
    if content.is_empty()
        && let Some(structured) = result.get("structuredContent")
    {
        content.push(text(
            serde_json::to_string_pretty(structured).map_err(|e| ToolError(e.to_string()))?,
        ));
    }
    let is_error = result["isError"].as_bool().unwrap_or(false);
    if is_error
        && !content
            .iter()
            .any(|c| matches!(c, Content::Text { text, .. } if !text.is_empty()))
    {
        content.push(text(format!("MCP tool {server}/{tool} returned an error")));
    }
    deduplicate_fallback_content(&mut result);
    let mut output = ToolOutput {
        content,
        is_error,
        details: Some(json!({"server":server,"tool":tool})),
        structured_content: Some(result),
    };
    limit(&mut output);
    Ok(output)
}

fn is_neg_zero(number: &Number) -> bool {
    number
        .as_f64()
        .is_some_and(|f| f == 0.0 && f.is_sign_negative())
}

fn int_eq_float(int: i128, float: f64) -> bool {
    let truncated = float as i128;
    truncated == int && (truncated as f64) == float
}

fn numbers_equal(left: &Number, right: &Number) -> bool {
    if is_neg_zero(left) != is_neg_zero(right) {
        return false;
    }
    match (left.as_i128(), right.as_i128()) {
        (Some(a), Some(b)) => a == b,
        (Some(a), None) => right.as_f64().is_some_and(|b| int_eq_float(a, b)),
        (None, Some(b)) => left.as_f64().is_some_and(|a| int_eq_float(b, a)),
        (None, None) => left
            .as_f64()
            .zip(right.as_f64())
            .is_some_and(|(a, b)| a == b),
    }
}

fn arrays_equivalent(left: &[Value], right: &[Value], depth: usize) -> bool {
    left.len() == right.len()
        && left
            .iter()
            .zip(right)
            .all(|(a, b)| json_equivalent(a, b, depth))
}

fn objects_equivalent(left: &Map<String, Value>, right: &Map<String, Value>, depth: usize) -> bool {
    left.len() == right.len()
        && left.iter().all(|(k, v)| {
            right
                .get(k)
                .is_some_and(|other| json_equivalent(v, other, depth))
        })
}

fn json_equivalent(left: &Value, right: &Value, depth: usize) -> bool {
    let Some(next) = depth.checked_sub(1) else {
        return false;
    };
    match (left, right) {
        (Value::Null, Value::Null) => true,
        (Value::Bool(a), Value::Bool(b)) => a == b,
        (Value::String(a), Value::String(b)) => a == b,
        (Value::Number(a), Value::Number(b)) => numbers_equal(a, b),
        (Value::Array(a), Value::Array(b)) => arrays_equivalent(a, b, next),
        (Value::Object(a), Value::Object(b)) => objects_equivalent(a, b, next),
        _ => false,
    }
}

fn is_equivalent_text_fallback(structured: &Value, content: &Value) -> bool {
    let Some([block]) = content.as_array().map(Vec::as_slice) else {
        return false;
    };
    let Some(fields) = block.as_object() else {
        return false;
    };
    if fields.len() != 2 || fields.get("type").and_then(Value::as_str) != Some("text") {
        return false;
    }
    let Some(raw) = fields.get("text").and_then(Value::as_str) else {
        return false;
    };
    serde_json::from_str::<Value>(raw)
        .ok()
        .is_some_and(|parsed| json_equivalent(structured, &parsed, MAX_JSON_EQ_DEPTH))
}

fn deduplicate_fallback_content(result: &mut Value) {
    let Some(object) = result.as_object_mut() else {
        return;
    };
    if object
        .get("isError")
        .is_some_and(|v| !v.is_null() && v.as_bool() != Some(false))
    {
        return;
    }
    let equivalent = object
        .get("structuredContent")
        .filter(|v| !v.is_null())
        .zip(object.get("content"))
        .is_some_and(|(structured, content)| is_equivalent_text_fallback(structured, content));
    if equivalent {
        object.remove("content");
    }
}

pub(super) fn resource(
    server: &str,
    uri: &str,
    mut contents: Vec<Value>,
) -> Result<ToolOutput, ToolError> {
    for resource in &mut contents {
        if let Some(object) = resource.as_object_mut() {
            object.remove("_meta");
        }
    }
    let mut content = vec![];
    for resource in &contents {
        if contents.len() > 1 {
            content.push(text(format!("{}:", string(resource, "uri"))));
        }
        content.push(block(
            server,
            &json!({"type":"resource","resource":resource}),
            true,
        )?);
    }
    if content.is_empty() {
        content.push(text(format!("Resource {uri} is empty.")));
    }
    let mut output = ToolOutput {
        content,
        structured_content: Some(json!({"server":server,"uri":uri,"contents":contents})),
        details: Some(json!({"server":server,"tool":"read_mcp_resource"})),
        ..ToolOutput::default()
    };
    limit(&mut output);
    Ok(output)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn result_preserves_structured_envelope_and_error_without_meta() {
        let output = convert("s", "t", json!({"content":[],"structuredContent":{"answer":42},"isError":true,"_meta":{"secret":true}}), false).unwrap();
        assert!(output.is_error);
        assert_eq!(
            output.structured_content.as_ref().unwrap()["structuredContent"]["answer"],
            42
        );
        assert!(
            output
                .structured_content
                .as_ref()
                .unwrap()
                .get("_meta")
                .is_none()
        );
        assert!(matches!(&output.content[0], Content::Text { text, .. } if text.contains("42")));
        let empty = convert("s", "t", json!({"content":[],"isError":true}), false).unwrap();
        assert_eq!(empty.content, vec![text("MCP tool s/t returned an error")]);
    }

    #[test]
    fn maps_text_images_resources_and_audio() {
        let output = convert("s", "t", json!({"content":[
            {"type":"text","text":"hello"}, {"type":"image","data":"aA==","mimeType":"image/png"},
            {"type":"resource","resource":{"uri":"x","text":"embedded"}},
            {"type":"resource","resource":{"uri":"x","blob":"aA==","mimeType":"image/png"}},
            {"type":"resource","resource":{"uri":"x","blob":"aA==","mimeType":"text/plain"}},
            {"type":"audio","data":"","mimeType":"audio/wav"},
            {"type":"resource_link","uri":"x","name":"link"}
        ]}), true).unwrap();
        assert_eq!(output.content[0], text("hello"));
        assert!(matches!(&output.content[1], Content::Image { .. }));
        assert_eq!(output.content[2], text("embedded"));
        assert!(matches!(&output.content[3], Content::Image { .. }));
        assert_eq!(output.content[4], text("h"));
        assert!(
            matches!(&output.content[6], Content::Text { text, .. } if text.contains("read_mcp_resource"))
        );
    }

    #[test]
    fn deduplicates_equivalent_text_fallback_ignoring_whitespace_and_key_order() {
        let exact = convert(
            "demo",
            "list",
            json!({
                "structuredContent": { "items": [1, 2, 3] },
                "content": [{ "type": "text", "text": "{\"items\":[1,2,3]}" }]
            }),
            false,
        )
        .unwrap();
        assert!(!exact.is_error);
        assert_eq!(exact.content, vec![text("{\"items\":[1,2,3]}")]);
        let envelope = exact.structured_content.as_ref().unwrap();
        assert_eq!(envelope["structuredContent"], json!({ "items": [1, 2, 3] }));
        assert!(envelope.get("content").is_none());

        let reordered = convert(
            "demo",
            "reordered",
            json!({
                "structuredContent": { "b": 2, "a": { "y": true, "x": 1 } },
                "content": [{
                    "type": "text",
                    "text": "  {\n  \"a\": {\n    \"x\": 1.0,\n    \"y\": true\n  },\n  \"b\": 2\n}  "
                }]
            }),
            false,
        )
        .unwrap();
        assert!(
            reordered
                .structured_content
                .as_ref()
                .unwrap()
                .get("content")
                .is_none()
        );
        assert!(
            matches!(&reordered.content[0], Content::Text { text, .. } if text.contains("\"x\": 1.0"))
        );
    }

    #[test]
    fn retains_non_equivalent_and_special_content_alongside_structured_content() {
        let cases = [
            (
                "different_json",
                json!({
                    "structuredContent": { "items": [1, 2, 3] },
                    "content": [{ "type": "text", "text": "{\"items\":[1,2,4]}" }]
                }),
            ),
            (
                "number_vs_string",
                json!({
                    "structuredContent": { "v": 1 },
                    "content": [{ "type": "text", "text": "{\"v\":\"1\"}" }]
                }),
            ),
            (
                "number_vs_bool",
                json!({
                    "structuredContent": { "v": 1 },
                    "content": [{ "type": "text", "text": "{\"v\":true}" }]
                }),
            ),
            (
                "negative_zero_vs_zero",
                json!({
                    "structuredContent": { "z": -0.0 },
                    "content": [{ "type": "text", "text": "{\"z\":0.0}" }]
                }),
            ),
            (
                "int_zero_vs_negative_zero",
                json!({
                    "structuredContent": { "z": 0 },
                    "content": [{ "type": "text", "text": "{\"z\":-0.0}" }]
                }),
            ),
            (
                "large_int_precision",
                json!({
                    "structuredContent": { "id": 9_007_199_254_740_993_u64 },
                    "content": [{ "type": "text", "text": "{\"id\":9007199254740992.0}" }]
                }),
            ),
            (
                "prose_summary",
                json!({
                    "structuredContent": { "items": [1, 2, 3] },
                    "content": [{ "type": "text", "text": "Found 3 items." }]
                }),
            ),
            (
                "multiple_blocks",
                json!({
                    "structuredContent": { "items": [1, 2, 3] },
                    "content": [
                        { "type": "text", "text": "{\"items\":[1,2,3]}" },
                        { "type": "text", "text": "extra" }
                    ]
                }),
            ),
            (
                "extra_block_metadata",
                json!({
                    "structuredContent": { "items": [1, 2, 3] },
                    "content": [{
                        "type": "text",
                        "text": "{\"items\":[1,2,3]}",
                        "annotations": { "audience": ["user"] }
                    }]
                }),
            ),
            (
                "image_block",
                json!({
                    "structuredContent": { "items": [1, 2, 3] },
                    "content": [{ "type": "image", "data": "aA==", "mimeType": "image/png" }]
                }),
            ),
            (
                "is_error_true",
                json!({
                    "isError": true,
                    "structuredContent": { "items": [1, 2, 3] },
                    "content": [{ "type": "text", "text": "{\"items\":[1,2,3]}" }]
                }),
            ),
            (
                "structured_content_null",
                json!({
                    "structuredContent": null,
                    "content": [{ "type": "text", "text": "null" }]
                }),
            ),
        ];

        for (label, payload) in cases {
            let output = convert("demo", label, payload, false).unwrap();
            let envelope = output.structured_content.as_ref().unwrap();
            assert!(
                envelope.get("content").is_some(),
                "{label}: expected content to be retained, got {envelope}"
            );
        }

        let mut deep = json!(1);
        for _ in 0..70 {
            deep = json!({ "n": deep });
        }
        let deep_text = serde_json::to_string(&deep).unwrap();
        let output = convert(
            "demo",
            "deep",
            json!({
                "structuredContent": deep,
                "content": [{ "type": "text", "text": deep_text }]
            }),
            false,
        )
        .unwrap();
        assert!(
            output
                .structured_content
                .as_ref()
                .unwrap()
                .get("content")
                .is_some(),
            "deep nesting above recursion cap should safely retain content"
        );
    }

    #[test]
    fn preserves_lossless_structured_content_when_limit_truncates_text_content() {
        let large = "a".repeat(25_000);
        let structured = json!({ "payload": large });
        let fallback_text = serde_json::to_string(&structured).unwrap();
        let output = convert(
            "demo",
            "large",
            json!({
                "structuredContent": structured,
                "content": [{ "type": "text", "text": fallback_text }]
            }),
            false,
        )
        .unwrap();
        let full_path = output
            .details
            .as_ref()
            .and_then(|d| d["fullOutputPath"].as_str())
            .map(str::to_owned);
        assert!(
            matches!(&output.content[0], Content::Text { text, .. } if text.contains("chars truncated"))
        );
        let envelope = output.structured_content.as_ref().unwrap();
        assert!(envelope.get("content").is_none());
        assert_eq!(
            envelope["structuredContent"]["payload"]
                .as_str()
                .unwrap()
                .len(),
            25_000
        );
        if let Some(path) = full_path {
            let _ = std::fs::remove_file(path);
        }
    }
}
