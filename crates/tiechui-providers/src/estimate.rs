//! Input-token heuristics used for trailing history and requests without usage.

use std::io::Cursor;

use base64::{Engine, engine::general_purpose::STANDARD};
use image::ImageReader;
use tiechui_model::{Content, Message, ModelRequest, ToolSpec};

// UTF-16 heuristic: 3.5 chars/token; image fallback equals 4800 chars (1372 tokens).
const FALLBACK_IMAGE_CHARS: u64 = 4800;
const FALLBACK_IMAGE_TOKENS: u64 = (FALLBACK_IMAGE_CHARS * 2).div_ceil(7);
const MAX_IMAGE_DIMENSION: u32 = 2000;
const PIXELS_PER_TOKEN: u64 = 750;
// Bounded header prefix (multiple of 4 Base64 chars -> 131,070 decoded bytes) avoids full decode.
const MAX_HEADER_BASE64_BYTES: usize = 174_760;

fn chars(text: &str) -> u64 {
    text.encode_utf16().count() as u64
}

fn image_dimensions_from_base64(data: &str) -> Option<(u32, u32)> {
    let trimmed = data.trim();
    if trimmed.is_empty() {
        return None;
    }
    let raw = trimmed.as_bytes();
    let prefix = if raw.len() > MAX_HEADER_BASE64_BYTES {
        &raw[..MAX_HEADER_BASE64_BYTES]
    } else {
        raw
    };
    let bytes = STANDARD.decode(prefix).ok()?;
    let mut reader = ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .ok()?;
    reader.no_limits();
    let (width, height) = reader.into_dimensions().ok()?;
    (width > 0 && height > 0).then_some((width, height))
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
            (text_chars * 2).div_ceil(7) + img_tokens
        })
        .sum()
}

pub fn input(messages: &[Message], tools: &[ToolSpec]) -> u64 {
    let mut input = self::messages(messages);
    for tool in tools {
        input += ((chars(&tool.name)
            + chars(&tool.description)
            + chars(&tool.input_schema.to_string()))
            * 2)
        .div_ceil(7);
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

    fn crc32(bytes: &[u8]) -> u32 {
        let mut crc = 0xffff_ffffu32;
        for &b in bytes {
            crc ^= u32::from(b);
            for _ in 0..8 {
                crc = if crc & 1 != 0 {
                    (crc >> 1) ^ 0xedb8_8320
                } else {
                    crc >> 1
                };
            }
        }
        !crc
    }

    fn png_chunk(kind: &[u8; 4], data: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(12 + data.len());
        out.extend_from_slice(&(data.len() as u32).to_be_bytes());
        out.extend_from_slice(kind);
        out.extend_from_slice(data);
        let mut crc_input = Vec::with_capacity(4 + data.len());
        crc_input.extend_from_slice(kind);
        crc_input.extend_from_slice(data);
        out.extend_from_slice(&crc32(&crc_input).to_be_bytes());
        out
    }

    fn header_only_png_b64(width: u32, height: u32) -> String {
        let mut bytes = b"\x89PNG\r\n\x1a\n".to_vec();
        let mut ihdr = Vec::with_capacity(13);
        ihdr.extend_from_slice(&width.to_be_bytes());
        ihdr.extend_from_slice(&height.to_be_bytes());
        ihdr.extend_from_slice(&[8, 2, 0, 0, 0]);
        bytes.extend_from_slice(&png_chunk(b"IHDR", &ihdr));
        bytes.extend_from_slice(&png_chunk(b"IDAT", &[0x78, 0x01]));
        STANDARD.encode(bytes)
    }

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
        let truncated_2000 = header_only_png_b64(2000, 2000);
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
