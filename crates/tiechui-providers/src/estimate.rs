//! Input-token heuristics used for trailing history and requests without usage.

use std::io::Cursor;

use base64::{Engine, engine::general_purpose::STANDARD};
use image::ImageReader;
use tiechui_model::{Content, Message, ModelRequest, ToolSpec};

const UTF16_CHARS_PER_TOKEN_NUMERATOR: u64 = 7;
const UTF16_CHARS_PER_TOKEN_DENOMINATOR: u64 = 2;
const FALLBACK_IMAGE_CHARS: u64 = 4800;
const FALLBACK_IMAGE_TOKENS: u64 = utf16_chars_to_tokens(FALLBACK_IMAGE_CHARS);
const MAX_IMAGE_DIMENSION: u32 = 2000;
const PIXELS_PER_TOKEN: u64 = 750;
const MAX_HEADER_BASE64_BYTES: usize = (128 * 1024 / 3) * 4;
const _: () = assert!(MAX_HEADER_BASE64_BYTES.is_multiple_of(4));

const fn utf16_chars_to_tokens(utf16_chars: u64) -> u64 {
    (utf16_chars * UTF16_CHARS_PER_TOKEN_DENOMINATOR).div_ceil(UTF16_CHARS_PER_TOKEN_NUMERATOR)
}

fn chars(text: &str) -> u64 {
    text.encode_utf16().count() as u64
}

fn image_dimensions_from_base64(data: &str) -> Option<(u32, u32)> {
    let raw = data.trim().as_bytes();
    if raw.is_empty() {
        return None;
    }
    let bytes = STANDARD
        .decode(&raw[..raw.len().min(MAX_HEADER_BASE64_BYTES)])
        .ok()?;
    let mut reader = ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .ok()?;
    reader.no_limits();
    reader
        .into_dimensions()
        .ok()
        .filter(|&(w, h)| w > 0 && h > 0)
}

fn tokens_for_dimensions(width: u32, height: u32) -> u64 {
    let (mut w, mut h) = (width, height);
    if w > MAX_IMAGE_DIMENSION {
        h = ((h as f64 * f64::from(MAX_IMAGE_DIMENSION) / w as f64).round() as u32).max(1);
        w = MAX_IMAGE_DIMENSION;
    }
    if h > MAX_IMAGE_DIMENSION {
        w = ((w as f64 * f64::from(MAX_IMAGE_DIMENSION) / h as f64).round() as u32).max(1);
        h = MAX_IMAGE_DIMENSION;
    }
    let pixels = u64::from(w).saturating_mul(u64::from(h));
    pixels.div_ceil(PIXELS_PER_TOKEN).max(1)
}

fn image_tokens(data: &str) -> u64 {
    image_dimensions_from_base64(data)
        .map_or(FALLBACK_IMAGE_TOKENS, |(w, h)| tokens_for_dimensions(w, h))
}

fn accumulate_content(content: &[Content]) -> (u64, u64) {
    content
        .iter()
        .fold((0u64, 0u64), |(text_chars, img_tokens), part| match part {
            Content::Text { text, .. } | Content::Thinking { text, .. } => {
                (text_chars + chars(text), img_tokens)
            }
            Content::Image { data, .. } => (text_chars, img_tokens + image_tokens(data)),
            Content::ToolCall(call) => (
                text_chars + chars(&call.name) + chars(&call.arguments.to_string()),
                img_tokens,
            ),
            Content::ToolResult(result) => {
                let (nested_chars, nested_images) = accumulate_content(&result.content);
                (text_chars + nested_chars, img_tokens + nested_images)
            }
        })
}

pub fn messages<'a>(messages: impl IntoIterator<Item = &'a Message>) -> u64 {
    messages
        .into_iter()
        .map(|message| {
            let (text_chars, img_tokens) = accumulate_content(&message.content);
            utf16_chars_to_tokens(text_chars) + img_tokens
        })
        .sum()
}

pub fn input(messages: &[Message], tools: &[ToolSpec]) -> u64 {
    let mut input = self::messages(messages);
    for tool in tools {
        input += utf16_chars_to_tokens(
            chars(&tool.name) + chars(&tool.description) + chars(&tool.input_schema.to_string()),
        );
    }
    input
}

pub(crate) fn clamp(request: &ModelRequest, window: u64, output: u64) -> u64 {
    if window == 0 {
        return output.max(1);
    }
    let input = request
        .input_tokens
        .unwrap_or_else(|| input(&request.messages, &request.tools));
    output.min(window.saturating_sub(input).saturating_sub(4096).max(1))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use image::{ImageBuffer, ImageFormat, Rgb};
    use tiechui_model::{Role, ToolResult};

    use super::*;

    const TRUNCATED_2000X2000_PNG_B64: &str =
        "iVBORw0KGgoAAAANSUhEUgAAB9AAAAfQCAIAAAAVWlMuAAAAAklEQVR4AewaftI=";

    fn solid_png_b64(width: u32, height: u32) -> String {
        let img = ImageBuffer::from_pixel(width, height, Rgb([40u8, 120, 200]));
        let mut buf = Cursor::new(Vec::new());
        img.write_to(&mut buf, ImageFormat::Png).unwrap();
        STANDARD.encode(buf.into_inner())
    }

    fn image_message(data: String) -> Message {
        Message {
            role: Role::User,
            content: vec![Content::Image {
                mime_type: "image/png".into(),
                data,
            }],
            opaque: None,
        }
    }

    #[test]
    fn estimate_distinguishes_thumbnail_from_large_image_by_dimensions() {
        let small = image_message(solid_png_b64(100, 100));
        let large = image_message(solid_png_b64(2000, 2000));
        let small_tokens = messages([&small]);
        let large_tokens = messages([&large]);
        assert_eq!(small_tokens, 14);
        assert_eq!(large_tokens, 5334);
        assert!(large_tokens > small_tokens * 100);
    }

    #[test]
    fn estimate_reads_header_only_without_pixel_decode_and_handles_tool_results() {
        let truncated_2000 = TRUNCATED_2000X2000_PNG_B64.to_owned();
        assert!(image::load_from_memory(&STANDARD.decode(&truncated_2000).unwrap()).is_err());

        let msg = Message {
            role: Role::Tool,
            content: vec![Content::ToolResult(ToolResult {
                call_id: "c1".into(),
                content: vec![Content::Image {
                    mime_type: "image/png".into(),
                    data: truncated_2000,
                }],
                is_error: false,
            })],
            opaque: None,
        };
        assert_eq!(messages([&msg]), 5334);
    }

    #[test]
    fn estimate_falls_back_to_conservative_constant_on_invalid_image_data() {
        let dummy = image_message("not-valid-base64!!!".into());
        assert_eq!(messages([&dummy]), FALLBACK_IMAGE_TOKENS);
        let non_image = image_message(STANDARD.encode(b"plain text bytes"));
        assert_eq!(messages([&non_image]), FALLBACK_IMAGE_TOKENS);
    }
}
