//! Normalizes `InputContent::Image` payloads arriving on `app-server` RPC endpoints.

use tiechui_protocol::{BtwAction, InputContent, Op, rpc};
use tiechui_tools::image::{ImageError, ProcessOptions, process_image_base64};
use tokio_util::sync::CancellationToken;

use super::{internal, invalid};

pub(super) async fn normalize_op(op: Op, cancel: CancellationToken) -> Result<Op, rpc::Error> {
    match op {
        Op::UserInput { content, delivery } => {
            let content = normalize_input_content(content, cancel).await?;
            Ok(Op::UserInput { content, delivery })
        }
        Op::CommandInput { name, data } if name == "btw" => {
            if let Ok(BtwAction::Send { content }) =
                serde_json::from_value::<BtwAction>(data.clone())
            {
                let content = normalize_input_content(content, cancel).await?;
                let data = serde_json::to_value(BtwAction::Send { content })
                    .map_err(|err| internal(err.to_string()))?;
                return Ok(Op::CommandInput { name, data });
            }
            Ok(Op::CommandInput { name, data })
        }
        other => Ok(other),
    }
}

pub(super) async fn normalize_input_content(
    content: Vec<InputContent>,
    cancel: CancellationToken,
) -> Result<Vec<InputContent>, rpc::Error> {
    if !content
        .iter()
        .any(|part| matches!(part, InputContent::Image { .. }))
    {
        return Ok(content);
    }
    tokio::task::spawn_blocking(move || normalize_blocking(content, &cancel))
        .await
        .map_err(|err| internal(format!("image processing task failed: {err}")))?
}

fn normalize_blocking(
    content: Vec<InputContent>,
    cancel: &CancellationToken,
) -> Result<Vec<InputContent>, rpc::Error> {
    content
        .into_iter()
        .map(|part| match part {
            InputContent::Image { data, .. } => {
                let processed =
                    process_image_base64(&data, Some(cancel), ProcessOptions::default())
                        .map_err(map_image_error)?;
                let (mime_type, data) = processed.into_mime_and_base64();
                Ok(InputContent::Image { mime_type, data })
            }
            other => Ok(other),
        })
        .collect()
}

fn map_image_error(err: ImageError) -> rpc::Error {
    match err {
        ImageError::Cancelled => internal("session ended"),
        other => invalid(format!("invalid image attachment: {other}")),
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use base64::{Engine, engine::general_purpose::STANDARD};
    use tiechui_protocol::InputDelivery;
    use tiechui_tools::image::{MAX_BASE64_BYTES, MAX_DIMENSION, inspect_dimensions};

    use super::*;

    const PNG_1X1_B64: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR4nGP4z8DwHwAFAAH/iZk9HQAAAABJRU5ErkJggg==";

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

    fn noisy_bmp_b64(width: u32, height: u32) -> String {
        let row_bytes = (width as usize * 3).next_multiple_of(4);
        let pixel_bytes = row_bytes * height as usize;
        let file_size = 54 + pixel_bytes;
        let mut out = Vec::with_capacity(file_size);
        out.extend_from_slice(b"BM");
        out.extend_from_slice(&(file_size as u32).to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(&54u32.to_le_bytes());
        out.extend_from_slice(&40u32.to_le_bytes());
        out.extend_from_slice(&(width as i32).to_le_bytes());
        out.extend_from_slice(&(height as i32).to_le_bytes());
        out.extend_from_slice(&1u16.to_le_bytes());
        out.extend_from_slice(&24u16.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(&(pixel_bytes as u32).to_le_bytes());
        out.extend_from_slice(&2835i32.to_le_bytes());
        out.extend_from_slice(&2835i32.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        let mut seed = 0x0123_4567_89ab_cdefu64;
        let pad = row_bytes - width as usize * 3;
        for _ in 0..height {
            for _ in 0..width {
                seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
                out.push((seed >> 56) as u8);
                out.push((seed >> 48) as u8);
                out.push((seed >> 40) as u8);
            }
            out.extend(std::iter::repeat_n(0u8, pad));
        }
        STANDARD.encode(out)
    }

    #[tokio::test]
    async fn normalize_op_compresses_oversized_images_and_rejects_pixel_bombs() {
        let cancel = CancellationToken::new();
        let big_b64 = noisy_bmp_b64(2200, 1200);
        assert!(big_b64.len() > MAX_BASE64_BYTES);

        let op = Op::UserInput {
            content: vec![
                InputContent::Text {
                    text: "look".into(),
                },
                InputContent::Image {
                    mime_type: "image/bmp".into(),
                    data: big_b64,
                },
            ],
            delivery: InputDelivery::FollowUp,
        };
        let normalized = normalize_op(op, cancel.clone()).await.unwrap();
        let Op::UserInput { content, .. } = normalized else {
            panic!("expected UserInput");
        };
        let InputContent::Image { mime_type, data } = &content[1] else {
            panic!("expected normalized Image");
        };
        assert!(mime_type == "image/jpeg" || mime_type == "image/png");
        assert!(data.len() < MAX_BASE64_BYTES);
        let decoded = STANDARD.decode(data).unwrap();
        let (w, h) = inspect_dimensions(&decoded).unwrap();
        assert!(w <= MAX_DIMENSION && h <= MAX_DIMENSION, "{w}x{h}");

        let bomb_op = Op::UserInput {
            content: vec![InputContent::Image {
                mime_type: "image/png".into(),
                data: header_only_png_b64(20_000, 20_000),
            }],
            delivery: InputDelivery::FollowUp,
        };
        let err = normalize_op(bomb_op, cancel.clone()).await.unwrap_err();
        assert_eq!(err.code, -32602);
        assert!(
            err.message.contains("decode memory limit"),
            "{}",
            err.message
        );

        let small = normalize_input_content(
            vec![InputContent::Image {
                mime_type: "image/png".into(),
                data: PNG_1X1_B64.into(),
            }],
            cancel,
        )
        .await
        .unwrap();
        assert_eq!(
            small,
            vec![InputContent::Image {
                mime_type: "image/png".into(),
                data: PNG_1X1_B64.into(),
            }]
        );
    }
}
