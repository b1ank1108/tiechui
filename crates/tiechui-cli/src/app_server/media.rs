use tiechui_protocol::{BtwAction, InputContent, Op, rpc};
use tiechui_tools::image::{ImageError, ProcessOptions, process_image_base64};
use tokio_util::sync::CancellationToken;

use super::{internal, invalid};

pub(super) async fn normalize_op(op: Op, cancel: CancellationToken) -> Result<Op, rpc::Error> {
    match op {
        Op::UserInput {
            content,
            delivery,
            client_id,
        } => {
            let content = normalize_input_content(content, cancel).await?;
            Ok(Op::UserInput {
                content,
                delivery,
                client_id,
            })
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
    if cancel.is_cancelled() {
        return Err(map_image_error(ImageError::Cancelled));
    }
    let cancel_after = cancel.clone();
    let normalized = tokio::task::spawn_blocking(move || normalize_blocking(content, &cancel))
        .await
        .map_err(|err| internal(format!("image processing task failed: {err}")))??;
    if cancel_after.is_cancelled() {
        return Err(map_image_error(ImageError::Cancelled));
    }
    Ok(normalized)
}

pub(super) fn normalize_blocking(
    content: Vec<InputContent>,
    cancel: &CancellationToken,
) -> Result<Vec<InputContent>, rpc::Error> {
    if cancel.is_cancelled() {
        return Err(map_image_error(ImageError::Cancelled));
    }
    let mut out = Vec::with_capacity(content.len());
    for part in content {
        if cancel.is_cancelled() {
            return Err(map_image_error(ImageError::Cancelled));
        }
        match part {
            InputContent::Image { data, .. } => {
                let processed =
                    process_image_base64(&data, Some(cancel), ProcessOptions::default())
                        .map_err(map_image_error)?;
                if cancel.is_cancelled() {
                    return Err(map_image_error(ImageError::Cancelled));
                }
                let (mime_type, data) = processed.into_mime_and_base64();
                if cancel.is_cancelled() {
                    return Err(map_image_error(ImageError::Cancelled));
                }
                out.push(InputContent::Image { mime_type, data });
            }
            other => out.push(other),
        }
    }
    if cancel.is_cancelled() {
        return Err(map_image_error(ImageError::Cancelled));
    }
    Ok(out)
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
    const PIXEL_BOMB_20000X20000_PNG_B64: &str =
        "iVBORw0KGgoAAAANSUhEUgAATiAAAE4gCAIAAABsEtFuAAAAAklEQVR4AewaftI=";
    const BMP_2200X1200_HEADER_B64: &str =
        "Qk222XgAAAAAADYAAAAoAAAAmAgAALAEAAABABgAAAAAAIDZeAATCwAAEwsAAAAAAAAAAAAA";

    fn oversized_bmp_b64() -> String {
        let mut out = STANDARD.decode(BMP_2200X1200_HEADER_B64).unwrap();
        let pixels = 2200 * 1200;
        out.reserve(pixels * 3);
        let mut state = 0x9e37_79b9_7f4a_7c15u64;
        for _ in 0..pixels {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            out.extend_from_slice(&state.to_le_bytes()[..3]);
        }
        STANDARD.encode(out)
    }

    #[tokio::test]
    async fn normalize_op_compresses_oversized_images_and_rejects_pixel_bombs() {
        let cancel = CancellationToken::new();
        let big_b64 = oversized_bmp_b64();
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
            client_id: None,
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
                data: PIXEL_BOMB_20000X20000_PNG_B64.into(),
            }],
            delivery: InputDelivery::FollowUp,
            client_id: None,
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

    #[tokio::test]
    async fn normalize_input_content_rejects_cancelled_token() {
        let cancel = CancellationToken::new();
        cancel.cancel();
        let err = normalize_input_content(
            vec![InputContent::Image {
                mime_type: "image/png".into(),
                data: PNG_1X1_B64.into(),
            }],
            cancel,
        )
        .await
        .unwrap_err();
        assert_eq!(err.message, "session ended");
    }
}
