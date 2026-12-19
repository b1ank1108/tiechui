use std::io::Write;
use std::path::PathBuf;

use tiechui_protocol::app::{VISUAL_MAX_BYTES, VISUAL_MAX_PER_REPLY};
use tiechui_session::SessionVisuals;

pub fn instructions(visuals: &SessionVisuals) -> String {
    include_str!("../resources/tiechui-visual/SKILL.md")
        .replace("{{kib}}", &(VISUAL_MAX_BYTES / 1024).to_string())
        .replace("{{count}}", &VISUAL_MAX_PER_REPLY.to_string())
        .replace(
            "{{directory}}",
            &serde_json::json!(visuals.directory().to_string_lossy()).to_string(),
        )
}

pub(crate) fn write_instructions(
    mut file: std::fs::File,
    visuals: &SessionVisuals,
) -> std::io::Result<()> {
    file.set_len(0)?;
    file.write_all(instructions(visuals).as_bytes())
}

/// The plugin lives beside the writable output, outside the agent's additional write grant.
pub(crate) async fn install_plugin(visuals: &SessionVisuals) -> Result<PathBuf, String> {
    const PLUGIN: &str = "tiechui-visuals";
    let visuals = visuals.clone();
    tokio::task::spawn_blocking(move || {
        visuals.open_directory()?;
        let mut dir = visuals.open_session_dir()?;
        for part in [PLUGIN, "skills", "tiechui-visual"] {
            dir = dir.ensure_subdir(part)?;
        }
        write_instructions(dir.open_read_write("SKILL.md")?, &visuals)?;
        Ok::<_, std::io::Error>(visuals.directory().with_file_name(PLUGIN))
    })
    .await
    .map_err(|error| error.to_string())?
    .map_err(|error| format!("cannot prepare session visual skill: {error}"))
}
