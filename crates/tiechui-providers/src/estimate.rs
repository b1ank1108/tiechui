//! Input-token heuristics used for trailing history and requests without usage.

use std::io::Cursor;

use base64::{Engine, engine::general_purpose::STANDARD};
use image::{ImageReader, Limits};
use tiechui_model::{Content, Message, ModelRequest, ToolSpec};

const UTF16_CHARS_PER_TOKEN_NUMERATOR: u64 = 7;
const UTF16_CHARS_PER_TOKEN_DENOMINATOR: u64 = 2;
const MAX_IMAGE_DIMENSION: u32 = 2000;
const PIXELS_PER_TOKEN: u64 = 750;
const FALLBACK_IMAGE_TOKENS: u64 =
    (MAX_IMAGE_DIMENSION as u64 * MAX_IMAGE_DIMENSION as u64).div_ceil(PIXELS_PER_TOKEN);
const MAX_HEADER_BASE64_BYTES: usize = (128 * 1024 / 3) * 4;
const MAX_HEADER_ALLOC_BYTES: u64 = 1024 * 1024;
const MAX_JPEG_MARKERS: usize = 128;
const _: () = assert!(MAX_HEADER_BASE64_BYTES.is_multiple_of(4));

const fn utf16_chars_to_tokens(utf16_chars: u64) -> u64 {
    (utf16_chars * UTF16_CHARS_PER_TOKEN_DENOMINATOR).div_ceil(UTF16_CHARS_PER_TOKEN_NUMERATOR)
}

fn chars(text: &str) -> u64 {
    text.encode_utf16().count() as u64
}

fn header_inspect_limits() -> Limits {
    let mut limits = Limits::default();
    limits.max_image_width = None;
    limits.max_image_height = None;
    limits.max_alloc = Some(MAX_HEADER_ALLOC_BYTES);
    limits
}

fn png_ihdr_dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    if bytes.len() < 24 || !bytes.starts_with(b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR") {
        return None;
    }
    let width = u32::from_be_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]);
    let height = u32::from_be_bytes([bytes[20], bytes[21], bytes[22], bytes[23]]);
    (width > 0 && height > 0).then_some((width, height))
}

fn decode_base64_window(raw: &[u8], byte_offset: usize, len: usize) -> Option<Vec<u8>> {
    let block_start = byte_offset / 3;
    let b64_start = block_start.checked_mul(4)?;
    let byte_end = byte_offset.checked_add(len)?;
    let b64_end = byte_end.div_ceil(3).checked_mul(4)?;
    if b64_end > raw.len() || raw[b64_start..b64_end].iter().any(u8::is_ascii_whitespace) {
        return None;
    }
    let decoded = STANDARD.decode(&raw[b64_start..b64_end]).ok()?;
    let rel = byte_offset - block_start * 3;
    if rel + len > decoded.len() {
        return None;
    }
    Some(decoded[rel..rel + len].to_vec())
}

fn is_jpeg_sof_marker(marker: u8) -> bool {
    matches!(
        marker,
        0xC0..=0xC3 | 0xC5..=0xC7 | 0xC9..=0xCB | 0xCD..=0xCF
    )
}

fn read_jpeg_marker(raw: &[u8], offset: &mut usize) -> Option<u8> {
    let mut head = decode_base64_window(raw, *offset, 2)?;
    if head[0] != 0xFF {
        return None;
    }
    let mut fill = 0usize;
    while head[1] == 0xFF {
        fill += 1;
        if fill > 16 {
            return None;
        }
        *offset = offset.checked_add(1)?;
        head = decode_base64_window(raw, *offset, 2)?;
    }
    Some(head[1])
}

fn read_jpeg_sof_dimensions(raw: &[u8], offset: usize) -> Option<(u32, u32)> {
    let sof = decode_base64_window(raw, offset, 9)?;
    let height = u32::from(u16::from_be_bytes([sof[5], sof[6]]));
    let width = u32::from(u16::from_be_bytes([sof[7], sof[8]]));
    (width > 0 && height > 0).then_some((width, height))
}

fn skip_jpeg_segment(raw: &[u8], offset: usize) -> Option<usize> {
    let len_bytes = decode_base64_window(raw, offset.checked_add(2)?, 2)?;
    let seg_len = usize::from(u16::from_be_bytes([len_bytes[0], len_bytes[1]]));
    if seg_len < 2 {
        return None;
    }
    offset.checked_add(2)?.checked_add(seg_len)
}

fn jpeg_dimensions_from_base64(raw: &[u8]) -> Option<(u32, u32)> {
    if !raw.starts_with(b"/9j/") {
        return None;
    }
    let mut offset = 2usize;
    for _ in 0..MAX_JPEG_MARKERS {
        let marker = read_jpeg_marker(raw, &mut offset)?;
        if matches!(marker, 0x01 | 0xD0..=0xD8) {
            offset = offset.checked_add(2)?;
            continue;
        }
        if matches!(marker, 0xD9 | 0xDA) {
            return None;
        }
        if is_jpeg_sof_marker(marker) {
            return read_jpeg_sof_dimensions(raw, offset);
        }
        offset = skip_jpeg_segment(raw, offset)?;
    }
    None
}

fn image_dimensions_from_base64(data: &str) -> Option<(u32, u32)> {
    let raw = data.trim().as_bytes();
    if raw.is_empty() {
        return None;
    }
    if let Some(dims) = jpeg_dimensions_from_base64(raw) {
        return Some(dims);
    }
    let bytes = STANDARD
        .decode(&raw[..raw.len().min(MAX_HEADER_BASE64_BYTES)])
        .ok()?;
    if let Some(dims) = png_ihdr_dimensions(&bytes) {
        return Some(dims);
    }
    let mut reader = ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .ok()?;
    reader.limits(header_inspect_limits());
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
        assert_eq!(FALLBACK_IMAGE_TOKENS, tokens_for_dimensions(2000, 2000));
        let dummy = image_message("not-valid-base64!!!".into());
        assert_eq!(messages([&dummy]), FALLBACK_IMAGE_TOKENS);
        let non_image = image_message(STANDARD.encode(b"plain text bytes"));
        assert_eq!(messages([&non_image]), FALLBACK_IMAGE_TOKENS);
    }

    #[test]
    fn estimate_scans_jpeg_sof_past_large_exif_and_icc_segments() {
        let mut jpeg = vec![0xFF, 0xD8];
        // Insert three 60 KiB APP2 segments (180 KiB > 128 KiB prefix window) before SOF0.
        for _ in 0..3 {
            let seg_len: u16 = 60_002;
            jpeg.extend_from_slice(&[0xFF, 0xE2]);
            jpeg.extend_from_slice(&seg_len.to_be_bytes());
            jpeg.extend(std::iter::repeat_n(0x42u8, 60_000));
        }
        // SOF0 marker with 2000x2000 dimensions.
        let sof_pos = jpeg.len();
        jpeg.extend_from_slice(&[0xFF, 0xC0, 0x00, 0x0B, 0x08]);
        jpeg.extend_from_slice(&2000u16.to_be_bytes());
        jpeg.extend_from_slice(&2000u16.to_be_bytes());
        jpeg.extend_from_slice(&[0x01, 0x01, 0x11, 0x00]);
        jpeg.extend_from_slice(&[0xFF, 0xD9]);

        let large_hdr = image_message(STANDARD.encode(&jpeg));
        assert_eq!(messages([&large_hdr]), 5334);

        // Same 180 KiB header on a 100x100 JPEG should read exact 100x100 -> 14 tokens.
        jpeg[sof_pos + 5..sof_pos + 7].copy_from_slice(&100u16.to_be_bytes());
        jpeg[sof_pos + 7..sof_pos + 9].copy_from_slice(&100u16.to_be_bytes());
        let small_hdr = image_message(STANDARD.encode(&jpeg));
        assert_eq!(messages([&small_hdr]), 14);

        // Trailing whitespace after SOF does not break bounded window scanning, while
        // whitespace inside a scanned marker window falls back conservatively.
        let mut tail_ws = STANDARD.encode(&jpeg);
        tail_ws.push_str("\n   AAAA");
        assert_eq!(messages([&image_message(tail_ws)]), 14);

        let header_ws = format!("/9j/\n{}", &STANDARD.encode(&jpeg)[4..]);
        assert_eq!(messages([&image_message(header_ws)]), FALLBACK_IMAGE_TOKENS);
    }
}
