use base64::{Engine, engine::general_purpose::STANDARD};
use serde_json::json;
use tiechui_plugin_api::model::Content;
use tiechui_plugin_api::tools::{ToolError, ToolOutput};
use tiechui_tools::image::{
    ImageError, ProcessOptions, ProcessedImage, default_decode_gate, process_image_bytes,
    sniff_mime,
};
use tokio_util::sync::CancellationToken;

pub(crate) fn mime(b: &[u8]) -> Option<&'static str> {
    sniff_mime(b)
}

pub(crate) fn read(
    bytes: Vec<u8>,
    mime: &str,
    cancel: &CancellationToken,
    auto_resize: bool,
) -> Result<ToolOutput, ToolError> {
    let options = ProcessOptions {
        auto_resize,
        max_source_bytes: None,
        gate: default_decode_gate(),
        wait_timeout: None,
    };
    match process_image_bytes(bytes, Some(cancel), options) {
        Ok(processed) => {
            let note = format_note(&processed);
            Ok(inline(processed.bytes, processed.mime_type, note))
        }
        Err(ImageError::Cancelled) => Err(ToolError("Operation aborted".into())),
        Err(err) => Ok(omitted(format_omitted(mime, err))),
    }
}

fn format_note(processed: &ProcessedImage) -> String {
    let mut note = format!("Read image file [{}]", processed.mime_type);
    if let Some(from) = processed.converted_from {
        note += &format!(
            "\n[Image converted from {from} to {}.]",
            processed.mime_type
        );
    }
    if processed.reencoded_for_limit
        && let (Some((orig_w, orig_h)), Some((out_w, out_h))) =
            (processed.original_dimensions, processed.output_dimensions)
    {
        note += &format!(
            "\n[Image: original {orig_w}x{orig_h}, displayed at {out_w}x{out_h}. Multiply coordinates by {:.2} to map to original image.]",
            orig_w as f64 / out_w as f64
        );
    }
    note
}

fn format_omitted(mime: &str, err: ImageError) -> String {
    let header = format!("Read image file [{mime}]");
    match err {
        ImageError::TooLargeToDecode { .. } => format!("{header}\n[Image omitted: {err}.]"),
        err if matches!(err, ImageError::ConvertFailed) || mime == "image/bmp" => format!(
            "{header}\n[Image omitted: could not be converted to a supported inline image format.]"
        ),
        _ => format!(
            "{header}\n[Image omitted: could not be resized below the inline image size limit.]"
        ),
    }
}

fn inline(data: Vec<u8>, output_mime: &str, note: String) -> ToolOutput {
    let data = STANDARD.encode(data);
    ToolOutput {
        content: vec![
            Content::Text {
                text: note.clone(),
                opaque: None,
            },
            Content::Image {
                mime_type: output_mime.into(),
                data: data.clone(),
            },
        ],
        structured_content: Some(
            json!({"type":"image","data":data,"mimeType":output_mime,"note":note}),
        ),
        ..Default::default()
    }
}

fn omitted(text: String) -> ToolOutput {
    let mut out = ToolOutput::text(text.clone());
    out.structured_content = Some(json!(text));
    out
}
