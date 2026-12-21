use std::io::Write;
use std::path::Path;

use serde::Deserialize;
use serde_json::{Value, json};
use tiechui_module_api::{
    Concurrency, Tool, ToolContext, ToolError, ToolOutput, async_trait,
    model::{ToolCall, ToolSpec},
};
use tiechui_protocol::app::VISUAL_MAX_BYTES;
use tiechui_session::SessionVisuals;

pub(crate) fn html_path(file: &str) -> Option<(impl Iterator<Item = &str> + Clone, &str)> {
    let mut parts = file.split('/');
    if file.contains(['\\', ':', '\0'])
        || parts.clone().any(|part| matches!(part, "" | "." | ".."))
        || !matches!(
            Path::new(file).extension().and_then(|ext| ext.to_str()),
            Some("html" | "htm")
        )
    {
        return None;
    }
    let name = parts.next_back()?;
    Some((parts, name))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Page {
    file: String,
    html: String,
}

pub(crate) struct WriteVisual {
    root: SessionVisuals,
    spec: ToolSpec,
}

impl WriteVisual {
    pub(crate) fn new(root: SessionVisuals) -> Self {
        Self {
            root,
            spec: ToolSpec {
                name: "write_visual".into(),
                description:
                    "Create a new self-contained HTML page in this chat's visual directory.".into(),
                input_schema: json!({
                    "type":"object", "required":["file", "html"], "additionalProperties":false,
                    "properties":{
                        "file":{"type":"string", "description":"A fresh .html or .htm filename without a path."},
                        "html":{"type":"string", "description":"Complete HTML with inline styles, scripts and data."}
                    }
                }),
            },
        }
    }

    pub(crate) async fn save(&self, arguments: Value) -> Result<String, String> {
        let Page { file, html } = serde_json::from_value(arguments).map_err(|e| e.to_string())?;
        if html_path(&file).is_none_or(|(mut parents, _)| parents.next().is_some()) {
            return Err("Expected a bare .html or .htm file name".into());
        }
        if html.len() as u64 > VISUAL_MAX_BYTES || html.contains('\0') {
            return Err(format!(
                "Expected UTF-8 HTML without NUL, at most {} KiB",
                VISUAL_MAX_BYTES / 1024
            ));
        }
        let root = self.root.clone();
        tokio::task::spawn_blocking(move || {
            let dir = root
                .open_directory()
                .map_err(|_| "Visual directory unavailable")?;
            let mut output = dir.create_temp(&file).map_err(|e| match e.kind() {
                std::io::ErrorKind::AlreadyExists => "Choose a new file name for this visual",
                _ => "Cannot create visual",
            })?;
            output
                .write_all(html.as_bytes())
                .map_err(|_| "Cannot write visual")?;
            Ok(format!("Created {file}"))
        })
        .await
        .map_err(|e| e.to_string())?
    }
}

#[async_trait]
impl Tool for WriteVisual {
    fn source(&self) -> Option<String> {
        Some("Built-in tools".into())
    }

    fn spec(&self) -> &ToolSpec {
        &self.spec
    }

    fn concurrency(&self, _: &Value) -> Concurrency {
        Concurrency::Exclusive
    }

    async fn run(&self, call: ToolCall, _: ToolContext) -> Result<ToolOutput, ToolError> {
        self.save(call.arguments)
            .await
            .map(ToolOutput::text)
            .map_err(ToolError)
    }
}
