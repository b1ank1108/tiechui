use std::io::{self, Read};
use std::path::Path;

use tiechui_config::private::{EntryKind, EntryStat, PrivateDir};
use tiechui_protocol::app::{
    VISUAL_MAX_BYTES, VISUAL_READ_ERROR_CODE, VisualReadError as Error, VisualReadParams,
    VisualReadResult,
};
use tiechui_protocol::rpc;
use tiechui_session::SessionVisuals;

use super::{Reply, Server, value};

pub(super) async fn read(server: &Server, client_id: u64, params: VisualReadParams) -> Reply {
    let live = server
        .live(&params.thread_id)
        .map_err(|_| failure(Error::NotFound))?;
    if !live.held_by(client_id) {
        return Err(failure(Error::NotFound));
    }
    let visuals = live
        .visuals
        .clone()
        .ok_or_else(|| failure(Error::NotEnabled))?;
    let html = tokio::task::spawn_blocking(move || read_html(&visuals, &params.file))
        .await
        .map_err(|_| failure(Error::ReadFailed))?
        .map_err(failure)?;
    if !live.held_by(client_id) {
        return Err(failure(Error::NotFound));
    }
    value(VisualReadResult { html })
}

fn failure(error: Error) -> rpc::Error {
    rpc::Error {
        code: VISUAL_READ_ERROR_CODE,
        message: "Cannot read session visual".into(),
        data: Some(serde_json::json!(error)),
    }
}

fn io_error(err: io::Error) -> Error {
    match err.kind() {
        io::ErrorKind::NotFound => Error::NotFound,
        io::ErrorKind::InvalidInput | io::ErrorKind::NotADirectory => Error::InvalidPath,
        _ => Error::ReadFailed,
    }
}

fn html_path(file: &str) -> Result<(impl Iterator<Item = &str> + Clone, &str), Error> {
    let mut parts = file.split('/');
    if file.contains(['\\', ':', '\0'])
        || parts.clone().any(|part| matches!(part, "" | "." | ".."))
        || !matches!(
            Path::new(file).extension().and_then(|ext| ext.to_str()),
            Some("html" | "htm")
        )
    {
        return Err(Error::InvalidPath);
    }
    let name = parts.next_back().ok_or(Error::InvalidPath)?;
    Ok((parts, name))
}

fn parent<'a>(
    visuals: &SessionVisuals,
    parts: impl Iterator<Item = &'a str>,
) -> Result<PrivateDir, Error> {
    let mut dir = visuals.open_directory().map_err(dir_error)?;
    for part in parts {
        dir = dir
            .open_parent_subdir(part)
            .map_err(dir_error)?
            .ok_or(Error::NotFound)?;
    }
    Ok(dir)
}

fn dir_error(err: io::Error) -> Error {
    if err.kind() == io::ErrorKind::NotFound {
        Error::NotFound
    } else {
        Error::InvalidPath
    }
}

fn check_file(stat: &EntryStat) -> Result<(), Error> {
    match stat.kind {
        EntryKind::Symlink => Err(Error::InvalidPath),
        EntryKind::File if stat.link_count != 1 || !stat.owned_by_current_user => {
            Err(Error::InvalidPath)
        }
        EntryKind::File if stat.size > VISUAL_MAX_BYTES => Err(Error::TooLarge),
        EntryKind::File => Ok(()),
        _ => Err(Error::NotFile),
    }
}

fn read_html(visuals: &SessionVisuals, file: &str) -> Result<String, Error> {
    let (parts, name) = html_path(file)?;
    let dir = parent(visuals, parts.clone())?;
    let before = dir.stat_entry(name.as_ref()).map_err(io_error)?;
    check_file(&before)?;
    let (input, opened) = dir
        .open_regular_read(name.as_ref())
        .map_err(io_error)?
        .ok_or(Error::NotFound)?;
    check_file(&opened)?;
    let root = visuals.directory();
    let resolved = root.join(file).canonicalize().map_err(io_error)?;
    if !resolved.starts_with(&root) || before.identity != opened.identity {
        return Err(Error::InvalidPath);
    }
    let mut bytes = Vec::new();
    input
        .take(VISUAL_MAX_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(io_error)?;
    if bytes.len() as u64 > VISUAL_MAX_BYTES {
        return Err(Error::TooLarge);
    }
    let current = parent(visuals, parts)?;
    let after = current.stat_entry(name.as_ref()).map_err(io_error)?;
    check_file(&after)?;
    if after.identity != opened.identity {
        return Err(Error::InvalidPath);
    }
    if bytes.contains(&0) {
        return Err(Error::NotText);
    }
    String::from_utf8(bytes).map_err(|_| Error::NotText)
}
