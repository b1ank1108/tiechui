use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Component, Path, PathBuf};

use serde_json::Value;
use sha2::{Digest, Sha256};
use tokio_util::sync::CancellationToken;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

pub fn run(args: &clap::ArgMatches) -> Result<()> {
    let profile = match args.get_one::<String>("profile") {
        Some(path) => PathBuf::from(path),
        None => tiechui_config::ConfigPaths::discover(&std::env::current_dir()?)?
            .user
            .parent()
            .ok_or("profile has no parent")?
            .to_owned(),
    };
    let explicit_prefix = args.get_one::<String>("prefix").is_some();
    let prefix = match args.get_one::<String>("prefix") {
        Some(path) => PathBuf::from(path),
        None => std::env::current_exe()?
            .parent()
            .and_then(Path::parent)
            .ok_or("executable has no prefix")?
            .to_owned(),
    };
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let cancel = CancellationToken::new();
    let (result, binary_checks_skipped) = runtime.block_on(async {
        let worker_cancel = cancel.clone();
        let mut worker = tokio::task::spawn_blocking(move || {
            inspect(&prefix, explicit_prefix, &profile, &worker_cancel)
        });
        tokio::select! {
            result = &mut worker => result?,
            _ = tokio::signal::ctrl_c() => {
                cancel.cancel();
                worker.await?
            }
        }
    })?;
    let mut output = std::io::stdout().lock();
    if binary_checks_skipped {
        writeln!(
            output,
            "INFO not installed by `cargo xtask install`; binary checks skipped"
        )?;
    }
    writeln!(
        output,
        "Config and grants: current unversioned formats; sessions: format_version {}. Permission session grants are memory-only.",
        tiechui_session::FORMAT_VERSION
    )?;
    let mut result = result;
    match tiechui_tools::exec::resolve_shell() {
        Ok(shell) => writeln!(output, "Shell: {}", shell.display())?,
        Err(error) => result.push(error.to_string()),
    }
    for finding in &result {
        writeln!(output, "FAIL {finding}")?;
    }
    if result.is_empty() {
        writeln!(output, "Doctor: OK")?;
        Ok(())
    } else {
        Err(format!("doctor found {} problem(s)", result.len()).into())
    }
}

fn check(cancel: &CancellationToken) -> Result<()> {
    if cancel.is_cancelled() {
        return Err("doctor cancelled".into());
    }
    Ok(())
}

fn fingerprint(path: &Path, cancel: &CancellationToken) -> Result<String> {
    let meta = fs::symlink_metadata(path)?;
    if !meta.is_file() {
        return Err("expected a regular binary".into());
    }
    let mut file = File::open(path)?;
    let mut hash = Sha256::new();
    let mut buffer = [0; 65536];
    loop {
        check(cancel)?;
        let count = file.read(&mut buffer)?;
        if count == 0 {
            return Ok(format!("{:x}", hash.finalize()));
        }
        hash.update(&buffer[..count]);
    }
}

#[cfg_attr(not(unix), allow(unused_variables))]
fn mode(path: &Path, expected: u32, findings: &mut Vec<String>) -> Result<()> {
    let meta = fs::symlink_metadata(path)?;
    if meta.file_type().is_symlink() {
        findings.push(format!("{}: symlink is not checked", path.display()));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if meta.permissions().mode() & 0o7777 != expected {
            findings.push(format!(
                "{}: expected permissions {expected:04o}",
                path.display()
            ));
        }
    }
    Ok(())
}

fn json(path: &Path) -> Result<Value> {
    Ok(serde_json::from_slice(&fs::read(path)?)?)
}

fn grants(path: &Path) -> Result<()> {
    let value = json(path)?;
    if path.file_name().is_some_and(|name| name == "trust.json") {
        serde_json::from_value::<BTreeMap<PathBuf, Option<bool>>>(value)?;
    } else {
        serde_json::from_value::<BTreeMap<String, String>>(value)?;
    }
    Ok(())
}

fn is_managed_worktree_dir(relative: &Path) -> bool {
    relative.starts_with("worktrees") && relative.components().count() == 3
}

fn is_bot_workspace_dir(relative: &Path) -> bool {
    relative.starts_with("bots") && relative.components().count() == 2
}

fn check_optional_regular_0600(path: &Path, findings: &mut Vec<String>) -> Result<bool> {
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(err) => {
            findings.push(format!("{}: {err}", path.display()));
            return Ok(false);
        }
    };
    if meta.file_type().is_symlink() {
        findings.push(format!("{}: symlink is not checked", path.display()));
        return Ok(false);
    }
    if !meta.is_file() {
        findings.push(format!(
            "{}: expected a regular profile file",
            path.display()
        ));
        return Ok(false);
    }
    mode(path, 0o600, findings)?;
    Ok(true)
}

fn check_bot_json(path: &Path, findings: &mut Vec<String>) -> Result<()> {
    let bot_json = path.join("bot.json");
    if !check_optional_regular_0600(&bot_json, findings)? {
        return Ok(());
    }
    let slug = path.file_name().and_then(|s| s.to_str()).unwrap_or("");
    let valid = fs::read(&bot_json)
        .ok()
        .and_then(|bytes| {
            serde_json::from_slice::<tiechui_protocol::app::BotDiskRecord>(&bytes).ok()
        })
        .is_some_and(|disk| disk.validate(slug).is_ok());
    if !valid {
        findings.push(format!("{}: invalid bot.json schema", bot_json.display()));
    }
    Ok(())
}

fn check_bot_memory_state(path: &Path, findings: &mut Vec<String>) -> Result<()> {
    let state_path = path.join(".memory-state.json");
    if !check_optional_regular_0600(&state_path, findings)? {
        return Ok(());
    }
    #[cfg(feature = "workspace")]
    if let Err(err) = tiechui_workspace::validate_bot_memory_state_file(&state_path) {
        findings.push(format!("{}: {err}", state_path.display()));
    }
    #[cfg(not(feature = "workspace"))]
    {
        let valid = json(&state_path).is_ok_and(|value| {
            value["version"] == 1
                && value["cursors"].is_object()
                && value["forgotten_facts"].is_array()
        });
        if !valid {
            findings.push(format!(
                "{}: invalid .memory-state.json schema",
                state_path.display()
            ));
        }
    }
    Ok(())
}

fn check_bot_dir(path: &Path, findings: &mut Vec<String>) -> Result<()> {
    check_bot_json(path, findings)?;
    check_bot_memory_state(path, findings)?;
    let _ = check_optional_regular_0600(&path.join(".memory.lock"), findings)?;
    Ok(())
}

fn deploy_symlink_spec(relative: &Path) -> Option<(&'static str, &'static str)> {
    if relative == Path::new("bin/chui") {
        Some(("../releases/", "chui"))
    } else if relative == Path::new("libexec/tiechui/rg") {
        Some(("../../releases/", "rg"))
    } else {
        None
    }
}

fn is_valid_deploy_slot(slot: &str) -> bool {
    let mut components = Path::new(slot).components();
    !slot.is_empty()
        && !slot.starts_with('.')
        && !slot.contains('\\')
        && matches!(components.next(), Some(Component::Normal(_)))
        && components.next().is_none()
}

fn parse_deploy_slot<'a>(target: &'a Path, prefix: &str, binary: &str) -> Option<&'a str> {
    let rest = target.to_str()?.strip_prefix(prefix)?;
    let (slot, name) = rest.split_once('/')?;
    if name != binary || !is_valid_deploy_slot(slot) {
        return None;
    }
    Some(slot)
}

fn deploy_target_exists(profile: &Path, slot: &str, binary: &str) -> bool {
    let releases = profile.join("releases");
    let slot_dir = releases.join(slot);
    let target = slot_dir.join(binary);
    fs::symlink_metadata(&releases).is_ok_and(|meta| meta.is_dir())
        && fs::symlink_metadata(&slot_dir).is_ok_and(|meta| meta.is_dir())
        && fs::symlink_metadata(&target).is_ok_and(|meta| meta.is_file())
}

fn check_symlink(
    path: &Path,
    relative: &Path,
    profile: &Path,
    findings: &mut Vec<String>,
) -> Result<()> {
    let Some((prefix, binary)) = deploy_symlink_spec(relative) else {
        findings.push(format!("{}: symlink is not checked", path.display()));
        return Ok(());
    };
    let target = fs::read_link(path)?;
    let valid = parse_deploy_slot(&target, prefix, binary)
        .is_some_and(|slot| deploy_target_exists(profile, slot, binary));
    if !valid {
        findings.push(format!("{}: invalid deployment symlink", path.display()));
    }
    Ok(())
}

#[cfg(unix)]
fn check_non_regular(
    path: &Path,
    relative: &Path,
    meta: &fs::Metadata,
    findings: &mut Vec<String>,
) -> Result<()> {
    use std::os::unix::fs::{FileTypeExt, PermissionsExt};
    if relative == Path::new("run/app-server.sock") && meta.file_type().is_socket() {
        if meta.permissions().mode() & 0o7777 != 0o600 {
            findings.push(format!("{}: expected permissions 0600", path.display()));
        }
        return Ok(());
    }
    Err("expected a regular profile file".into())
}

#[cfg(not(unix))]
fn check_non_regular(
    _path: &Path,
    _relative: &Path,
    _meta: &fs::Metadata,
    _findings: &mut Vec<String>,
) -> Result<()> {
    Err("expected a regular profile file".into())
}

fn check_worktree_registry(path: &Path, findings: &mut Vec<String>) -> Result<()> {
    mode(path, 0o600, findings)?;
    let value = json(path)?;
    if value["version"] != 1 || !value["worktrees"].is_array() {
        return Err("invalid worktree registry schema".into());
    }
    Ok(())
}

fn check_bot_projects(path: &Path, findings: &mut Vec<String>) -> Result<()> {
    mode(path, 0o600, findings)?;
    let value = json(path)?;
    if value["version"] != 1 || !value["projects"].is_array() {
        return Err("invalid bot projects schema".into());
    }
    serde_json::from_value::<Vec<tiechui_protocol::BotProjectEntry>>(value["projects"].clone())
        .map_err(|_| "invalid bot projects schema")?;
    if let Some(open) = value.get("open_projects") {
        if !open.is_array() {
            return Err("invalid bot projects schema".into());
        }
        serde_json::from_value::<Vec<tiechui_protocol::BotProjectEntry>>(open.clone())
            .map_err(|_| "invalid bot projects schema")?;
    }
    Ok(())
}

fn check_bot_grants(path: &Path, findings: &mut Vec<String>) -> Result<()> {
    mode(path, 0o600, findings)?;
    #[cfg(feature = "workspace")]
    {
        tiechui_workspace::validate_bot_grants_file(path)?;
    }
    #[cfg(not(feature = "workspace"))]
    {
        let value = json(path)?;
        if value["version"] != 1 || !value["projects"].is_array() || !value["sessions"].is_array() {
            return Err("invalid bots/grants.json schema".into());
        }
    }
    Ok(())
}

fn check_bots_file(path: &Path, relative: &Path, findings: &mut Vec<String>) -> Option<Result<()>> {
    if relative == Path::new("bots/projects.json") {
        Some(check_bot_projects(path, findings))
    } else if relative == Path::new("bots/grants.json") {
        Some(check_bot_grants(path, findings))
    } else {
        None
    }
}

fn check_project_tasks_file(path: &Path, findings: &mut Vec<String>) -> Result<()> {
    mode(path, 0o600, findings)?;
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return Err("unexpected file in tasks directory".into());
    };
    if name.starts_with('.') && name.ends_with(".lock") {
        return Ok(());
    }
    if !name.starts_with('.') && name.ends_with(".json") {
        #[cfg(feature = "workspace")]
        {
            tiechui_workspace::validate_tasks_disk_file(path)?;
        }
        #[cfg(not(feature = "workspace"))]
        {
            let value = json(path)?;
            let has_scope = value["scope"].is_object() || value["project_path"].is_string();
            if value["format_version"] != 1 || !has_scope || !value["tasks"].is_array() {
                return Err("invalid project tasks schema".into());
            }
        }
        return Ok(());
    }
    Err("unexpected file in tasks directory".into())
}

fn check_mcp_tools_cache(path: &Path, findings: &mut Vec<String>) -> Result<()> {
    mode(path, 0o600, findings)?;
    let value = json(path)?;
    if value["version"] != 1 || !value["servers"].is_object() {
        return Err("invalid MCP tools cache schema".into());
    }
    Ok(())
}

fn is_bot_session_credential(relative: &Path) -> bool {
    if relative.parent() != Some(Path::new("run")) {
        return false;
    }
    relative
        .file_name()
        .and_then(|n| n.to_str())
        .and_then(|s| s.strip_prefix("bot-session-"))
        .and_then(|s| s.strip_suffix(".json"))
        .is_some_and(|id| !id.is_empty())
}

fn is_task_session_credential(relative: &Path) -> bool {
    if relative.parent() != Some(Path::new("run")) {
        return false;
    }
    relative
        .file_name()
        .and_then(|n| n.to_str())
        .and_then(|s| s.strip_prefix("task-session-"))
        .and_then(|s| s.strip_suffix(".json"))
        .is_some_and(|id| !id.is_empty())
}

fn is_claude_mcp_config(relative: &Path) -> bool {
    if relative.parent() != Some(Path::new("run")) {
        return false;
    }
    relative
        .file_name()
        .and_then(|n| n.to_str())
        .and_then(|s| s.strip_prefix("claude-mcp-"))
        .and_then(|s| s.strip_suffix(".json"))
        .is_some_and(|id| !id.is_empty())
}

fn is_private_metadata_only(relative: &Path) -> bool {
    relative == Path::new("secrets.env")
        || relative == Path::new("bots/.lock")
        || relative.starts_with("mcp-oauth")
        || relative.starts_with("tokens")
        || is_bot_session_credential(relative)
        || is_task_session_credential(relative)
        || is_claude_mcp_config(relative)
}

enum PtcDoctorLock {
    Proceed(Option<tiechui_module_ptc::DoctorLockGuard>),
    Stop,
}

fn has_regular_lock_file(lock_path: &Path) -> Result<bool> {
    match fs::symlink_metadata(lock_path) {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Ok(meta) => Ok(!meta.file_type().is_symlink() && meta.is_file()),
        Err(err) => Err(err.into()),
    }
}

fn acquire_ptc_doctor_lock(path: &Path, findings: &mut Vec<String>) -> Result<PtcDoctorLock> {
    let lock_path = path.join(".lock");
    if !has_regular_lock_file(&lock_path)? {
        return Ok(PtcDoctorLock::Proceed(None));
    }
    match tiechui_module_ptc::try_lock_existing_state_for_doctor(path) {
        Ok(tiechui_module_ptc::DoctorStateLock::NoLockFile) => Ok(PtcDoctorLock::Proceed(None)),
        Ok(tiechui_module_ptc::DoctorStateLock::Acquired(guard)) => {
            Ok(PtcDoctorLock::Proceed(Some(guard)))
        }
        Ok(tiechui_module_ptc::DoctorStateLock::Busy) => {
            findings.push(format!(
                "{}: PTC store is currently in use by another operation",
                path.display()
            ));
            Ok(PtcDoctorLock::Stop)
        }
        Err(err) => {
            findings.push(format!("{}: {err}", lock_path.display()));
            Ok(PtcDoctorLock::Stop)
        }
    }
}

fn check_ptc_state_dir(
    path: &Path,
    findings: &mut Vec<String>,
    cancel: &CancellationToken,
) -> Result<()> {
    let _guard = match acquire_ptc_doctor_lock(path, findings)? {
        PtcDoctorLock::Proceed(guard) => guard,
        PtcDoctorLock::Stop => return Ok(()),
    };
    for entry in fs::read_dir(path)? {
        check(cancel)?;
        check_ptc_session_slot(&entry?.path(), findings, cancel)?;
    }
    Ok(())
}

fn check_ptc_lock_file(path: &Path, meta: &fs::Metadata, findings: &mut Vec<String>) -> Result<()> {
    if !meta.is_file() {
        findings.push(format!(
            "{}: expected a regular profile file",
            path.display()
        ));
        return Ok(());
    }
    mode(path, 0o600, findings)
}

fn check_ptc_session_slot(
    path: &Path,
    findings: &mut Vec<String>,
    cancel: &CancellationToken,
) -> Result<()> {
    let meta = fs::symlink_metadata(path)?;
    if meta.file_type().is_symlink() {
        findings.push(format!("{}: symlink is not checked", path.display()));
        return Ok(());
    }
    let name = path.file_name().and_then(|s| s.to_str()).unwrap_or("");
    if name == ".lock" {
        return check_ptc_lock_file(path, &meta, findings);
    }
    if !meta.is_dir() {
        findings.push(format!(
            "{}: unexpected file in state/ptc directory",
            path.display()
        ));
        return Ok(());
    }
    if tiechui_module_ptc::validate_session_id(name).is_err() {
        findings.push(format!(
            "{}: invalid PTC session directory name",
            path.display()
        ));
        return Ok(());
    }
    mode(path, 0o700, findings)?;
    check_ptc_session_dir(path, findings, cancel)
}

fn check_ptc_session_dir(
    path: &Path,
    findings: &mut Vec<String>,
    cancel: &CancellationToken,
) -> Result<()> {
    for entry in fs::read_dir(path)? {
        check(cancel)?;
        check_ptc_session_entry(&entry?.path(), findings)?;
    }
    Ok(())
}

fn check_ptc_session_entry(path: &Path, findings: &mut Vec<String>) -> Result<()> {
    let meta = fs::symlink_metadata(path)?;
    if meta.file_type().is_symlink() {
        findings.push(format!("{}: symlink is not checked", path.display()));
        return Ok(());
    }
    if !meta.is_file() {
        findings.push(format!(
            "{}: expected a regular profile file",
            path.display()
        ));
        return Ok(());
    }
    if path.file_name().and_then(|n| n.to_str()) != Some("store.jsonl") {
        findings.push(format!(
            "{}: unexpected file in PTC session directory",
            path.display()
        ));
        return Ok(());
    }
    mode(path, 0o600, findings)?;
    if let Err(err) = tiechui_module_ptc::validate_store_file(path) {
        findings.push(format!(
            "{}: invalid PTC store JSONL ({err})",
            path.display()
        ));
    }
    Ok(())
}

fn walk_dir(
    path: &Path,
    relative: &Path,
    profile: &Path,
    findings: &mut Vec<String>,
    cancel: &CancellationToken,
) -> Result<()> {
    if relative == Path::new("bot-groups") {
        return Ok(());
    }
    mode(path, 0o700, findings)?;
    if is_managed_worktree_dir(relative) {
        return Ok(());
    }
    if is_bot_workspace_dir(relative) {
        return check_bot_dir(path, findings);
    }
    if relative == Path::new("state/ptc") {
        return check_ptc_state_dir(path, findings, cancel);
    }
    for entry in fs::read_dir(path)? {
        let path = entry?.path();
        if let Err(error) = walk(&path, profile, findings, cancel) {
            check(cancel)?;
            findings.push(format!("{}: {error}", path.display()));
        }
    }
    Ok(())
}

fn sanitize_config_text(raw: &str) -> String {
    let redacted = tiechui_config::redact_proxy_secrets(raw);
    let mut collapsed = String::with_capacity(redacted.len());
    let mut prev_space = false;
    for ch in redacted.chars() {
        if ch.is_control() || ch.is_whitespace() {
            if !prev_space && !collapsed.is_empty() {
                collapsed.push(' ');
                prev_space = true;
            }
        } else {
            collapsed.push(ch);
            prev_space = false;
        }
    }
    while collapsed.ends_with(' ') {
        collapsed.pop();
    }
    collapsed
}

fn check_config_toml(path: &Path, findings: &mut Vec<String>) -> Result<()> {
    let report = tiechui_config::inspect_user_config(path);
    for diagnostic in report.diagnostics {
        if diagnostic.reason == tiechui_config::IgnoredReason::SectionFallback {
            findings.push(sanitize_config_text(&diagnostic.to_string()));
        }
    }
    if let Some(error) = report.error {
        let message = sanitize_config_text(&error.message);
        let detail = if error.key.is_empty() || error.key == "<document>" || error.key == "<file>" {
            message
        } else {
            format!("{}: {message}", error.key)
        };
        return Err(format!("invalid config schema ({detail})").into());
    }
    Ok(())
}

fn walk(
    path: &Path,
    profile: &Path,
    findings: &mut Vec<String>,
    cancel: &CancellationToken,
) -> Result<()> {
    check(cancel)?;
    let meta = fs::symlink_metadata(path)?;
    let relative = path.strip_prefix(profile)?;
    if meta.file_type().is_symlink() {
        return check_symlink(path, relative, profile, findings);
    }
    if meta.is_dir() {
        return walk_dir(path, relative, profile, findings, cancel);
    }
    if !meta.is_file() {
        return check_non_regular(path, relative, &meta, findings);
    }
    if relative == Path::new("worktrees/registry.json") {
        return check_worktree_registry(path, findings);
    }
    if let Some(result) = check_bots_file(path, relative, findings) {
        return result;
    }
    if relative.parent() == Some(Path::new("tasks")) {
        return check_project_tasks_file(path, findings);
    }
    if relative == Path::new("cache/mcp-tools.json") {
        return check_mcp_tools_cache(path, findings);
    }
    if relative == Path::new("state/ptc") {
        return Err("expected state/ptc to be a directory".into());
    }
    if is_private_metadata_only(relative) {
        // Only metadata is inspected: credential bytes are never opened.
        mode(path, 0o600, findings)?;
    } else if relative == Path::new("config.toml") {
        check_config_toml(path, findings)?;
    } else if relative == Path::new("providers.toml") {
        let providers =
            tiechui_config::load_providers(path).map_err(|_| "invalid providers schema")?;
        if providers
            .values()
            .any(|provider| provider.api_key.is_some())
        {
            mode(path, 0o600, findings)?;
        }
    } else if relative.starts_with("sessions") && path.extension().is_some_and(|ext| ext == "jsonl")
    {
        let mut header = String::new();
        BufReader::new(File::open(path)?)
            .take(1024 * 1024)
            .read_line(&mut header)?;
        let header: tiechui_session::Header = serde_json::from_str(&header)?;
        if header.format_version != tiechui_session::FORMAT_VERSION
            || header.id.is_empty()
            || !header.cwd.is_absolute()
        {
            return Err("invalid session header or unsupported format_version".into());
        }
    } else if relative == Path::new("trust.json") || relative == Path::new("hooks-trust.json") {
        grants(path)?;
    }
    Ok(())
}

fn inspect(
    prefix: &Path,
    explicit_prefix: bool,
    profile: &Path,
    cancel: &CancellationToken,
) -> Result<(Vec<String>, bool)> {
    let mut findings = Vec::new();
    let state = prefix.join(".tiechui-install");
    if state.join("journal.json").try_exists()? {
        findings.push("interrupted install: rerun xtask install or uninstall to recover".into());
    }
    let ownership = state.join("ownership.json");
    let mut binary_checks_skipped = false;
    let installed = (|| -> Result<()> {
        if matches!(fs::symlink_metadata(&ownership), Err(error) if error.kind() == std::io::ErrorKind::NotFound)
        {
            if explicit_prefix {
                return Err(
                    format!("missing ownership record for prefix {}", prefix.display()).into(),
                );
            }
            binary_checks_skipped = true;
            return Ok(());
        }
        for path in [prefix, &prefix.join("bin"), &state, &ownership] {
            if fs::symlink_metadata(path)?.file_type().is_symlink() {
                return Err("symlink in installation path".into());
            }
        }
        let record = json(&ownership)?;
        if record["schema_version"] != 1 || record["files"].as_object().map(|v| v.len()) != Some(2)
        {
            return Err("unsupported ownership schema".into());
        }
        for name in ["chui", "tiechui"] {
            check(cancel)?;
            let path = prefix.join("bin").join(name);
            match fingerprint(&path, cancel) {
                Ok(hash) if record["files"][name]["sha256"] == hash => {
                    mode(&path, 0o755, &mut findings)?;
                }
                Ok(_) => findings.push(format!("{}: checksum mismatch", path.display())),
                Err(error) => findings.push(format!("{}: {error}", path.display())),
            }
        }
        Ok(())
    })();
    if let Err(error) = installed {
        findings.push(format!("{}: {error}", ownership.display()));
    }
    if let Err(error) = walk(profile, profile, &mut findings, cancel) {
        findings.push(format!("{}: {error}", profile.display()));
    }
    check(cancel)?;
    Ok((findings, binary_checks_skipped))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    fn make_dir_0700(path: &Path) {
        use std::os::unix::fs::PermissionsExt;
        fs::create_dir_all(path).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
    }

    #[cfg(unix)]
    fn write_file_0600(path: &Path, content: &str) {
        use std::os::unix::fs::PermissionsExt;
        fs::write(path, content).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn doctor_silently_skips_legacy_bot_groups_dir_and_accepts_legacy_bot_group_tasks_untouched() {
        use std::os::unix::fs::PermissionsExt;
        let root = tempfile::tempdir().unwrap();
        let profile = root.path().join("profile");
        let groups = profile.join("bot-groups");
        let room = groups.join("review");
        let seats = room.join("seats").join("seat-1");
        let tasks = profile.join("tasks");
        for dir in [&profile, &groups, &room, &seats, &tasks] {
            make_dir_0700(dir);
        }
        let group_json_path = room.join("group.json");
        let group_json_raw = r#"{"id":"review","slug":"review","name":"Review","revision":1}"#;
        let messages_path = room.join("messages.jsonl");
        let messages_raw = "{\"id\":\"m1\",\"text\":\"legacy\"}\n";
        let lock_path = groups.join(".lock");
        write_file_0600(&group_json_path, group_json_raw);
        write_file_0600(&messages_path, messages_raw);
        write_file_0600(&lock_path, "");
        fs::set_permissions(&messages_path, fs::Permissions::from_mode(0o644)).unwrap();
        fs::set_permissions(&groups, fs::Permissions::from_mode(0o755)).unwrap();

        let group_task_path = tasks.join("legacy-group-task.json");
        let group_task_raw = r#"{"format_version":1,"scope":{"kind":"bot_group","group_id":"bg-review"},"next_number":2,"tasks":[{"id":"t1","number":1,"scope":{"kind":"bot_group","group_id":"bg-review"},"order":0,"title":"Legacy group task","description":"","status":"todo","priority":"none","labels":[],"steps":[],"linked_sessions":[],"group_origin":{"group_id":"bg-review","thread_id":"th-1"},"created_by":{"kind":"user"},"source":"local","external_ref":null,"created_at":1,"updated_at":1}]}"#;
        write_file_0600(&group_task_path, group_task_raw);

        let project_task_path = tasks.join("project-with-group-origin.json");
        let project_task_raw = r#"{"format_version":1,"scope":{"kind":"project","project_path":"/tmp/demo"},"project_path":"/tmp/demo","next_number":2,"tasks":[{"id":"t2","number":1,"scope":{"kind":"project","project_path":"/tmp/demo"},"project_path":"/tmp/demo","order":0,"title":"Legacy project task","description":"","status":"todo","priority":"none","labels":[],"steps":[],"linked_sessions":[],"group_origin":{"group_id":"bg-review"},"created_by":{"kind":"user"},"source":"local","external_ref":null,"created_at":2,"updated_at":2}]}"#;
        write_file_0600(&project_task_path, project_task_raw);

        let findings = inspect(root.path(), false, &profile, &CancellationToken::new())
            .unwrap()
            .0;
        assert!(findings.is_empty(), "{findings:?}");

        assert_eq!(
            fs::read_to_string(&group_json_path).unwrap(),
            group_json_raw
        );
        assert_eq!(fs::read_to_string(&messages_path).unwrap(), messages_raw);
        assert!(lock_path.is_file());
        assert!(seats.is_dir());
        assert_eq!(
            fs::read_to_string(&group_task_path).unwrap(),
            group_task_raw
        );
        assert_eq!(
            fs::read_to_string(&project_task_path).unwrap(),
            project_task_raw
        );
    }

    #[cfg(unix)]
    struct PtcProfile {
        root: tempfile::TempDir,
        profile: PathBuf,
        ptc: PathBuf,
        cancel: CancellationToken,
    }

    #[cfg(unix)]
    impl PtcProfile {
        fn inspect(&self) -> Vec<String> {
            inspect(self.root.path(), false, &self.profile, &self.cancel)
                .unwrap()
                .0
        }
    }

    #[cfg(unix)]
    fn setup_ptc_profile() -> PtcProfile {
        let root = tempfile::tempdir().unwrap();
        let profile = root.path().join("profile");
        let state = profile.join("state");
        let ptc = state.join("ptc");
        make_dir_0700(&profile);
        make_dir_0700(&state);
        make_dir_0700(&ptc);
        PtcProfile {
            root,
            profile,
            ptc,
            cancel: CancellationToken::new(),
        }
    }

    #[cfg(unix)]
    #[test]
    fn doctor_accepts_valid_ptc_store_and_empty_ptc_dir() {
        let fixture = setup_ptc_profile();
        let session = fixture.ptc.join("session-1");

        let findings = fixture.inspect();
        assert!(findings.is_empty(), "{findings:?}");
        assert!(!fixture.ptc.join(".lock").exists());

        make_dir_0700(&session);
        write_file_0600(
            &session.join("store.jsonl"),
            "{\"op\":\"owner\",\"path\":\"/tmp/session-1.jsonl\"}\n\
             {\"op\":\"set\",\"key\":\"summary\",\"value\":{\"count\":42}}\n\
             {\"op\":\"del\",\"key\":\"old\"}\n",
        );
        let findings = fixture.inspect();
        assert!(findings.is_empty(), "{findings:?}");
        assert!(!fixture.ptc.join(".lock").exists());

        write_file_0600(&session.join("store.jsonl"), "");
        let findings = fixture.inspect();
        assert!(findings.is_empty(), "{findings:?}");
    }

    #[cfg(unix)]
    #[test]
    fn doctor_rejects_bad_ptc_modes_unexpected_files_and_corrupt_jsonl() {
        use std::os::unix::fs::PermissionsExt;
        let fixture = setup_ptc_profile();
        let session = fixture.ptc.join("session-1");
        make_dir_0700(&session);
        let store_file = session.join("store.jsonl");
        write_file_0600(&store_file, "{\"op\":\"set\",\"key\":\"a\",\"value\":1}\n");

        fs::set_permissions(&store_file, fs::Permissions::from_mode(0o644)).unwrap();
        let findings = fixture.inspect();
        assert!(
            findings
                .iter()
                .any(|f| f.contains("expected permissions 0600")),
            "{findings:?}"
        );

        fs::set_permissions(&store_file, fs::Permissions::from_mode(0o600)).unwrap();
        write_file_0600(&store_file, "{\"op\":\"set\",\"key\":\"a\"");
        let findings = fixture.inspect();
        assert!(
            findings
                .iter()
                .any(|f| f.contains("invalid PTC store JSONL")),
            "{findings:?}"
        );

        write_file_0600(&store_file, "{\"op\":\"set\",\"key\":\"a\",\"value\":1}\n");
        let extra = session.join("extra.txt");
        write_file_0600(&extra, "nope");
        let findings = fixture.inspect();
        assert!(
            findings.iter().any(|f| f.contains("unexpected file")),
            "{findings:?}"
        );
        fs::remove_file(&extra).unwrap();

        let stray = fixture.ptc.join("stray.txt");
        write_file_0600(&stray, "nope");
        let findings = fixture.inspect();
        assert!(
            findings.iter().any(|f| f.contains("unexpected file")),
            "{findings:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn doctor_rejects_ptc_symlinks() {
        use std::os::unix::fs::symlink;
        let fixture = setup_ptc_profile();
        let outside = fixture.root.path().join("outside.jsonl");
        write_file_0600(&outside, "{\"op\":\"set\",\"key\":\"a\",\"value\":1}\n");

        let session = fixture.ptc.join("session-1");
        make_dir_0700(&session);
        symlink(&outside, session.join("store.jsonl")).unwrap();

        let findings = fixture.inspect();
        assert!(
            findings
                .iter()
                .any(|f| f.contains("symlink is not checked")),
            "{findings:?}"
        );

        fs::remove_file(session.join("store.jsonl")).unwrap();
        symlink(fixture.root.path(), fixture.ptc.join("session-link")).unwrap();
        let findings = fixture.inspect();
        assert!(
            findings
                .iter()
                .any(|f| f.contains("symlink is not checked")),
            "{findings:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn doctor_validates_ptc_state_lock_file() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let fixture = setup_ptc_profile();

        let lock = fixture.ptc.join(".lock");
        write_file_0600(&lock, "");
        let findings = fixture.inspect();
        assert!(findings.is_empty(), "{findings:?}");

        fs::set_permissions(&lock, fs::Permissions::from_mode(0o644)).unwrap();
        let findings = fixture.inspect();
        assert!(
            findings
                .iter()
                .any(|f| f.contains("expected permissions 0600")),
            "{findings:?}"
        );

        fs::remove_file(&lock).unwrap();
        let outside = fixture.root.path().join("outside.lock");
        write_file_0600(&outside, "");
        symlink(&outside, &lock).unwrap();
        let findings = fixture.inspect();
        assert!(
            findings
                .iter()
                .any(|f| f.contains("symlink is not checked")),
            "{findings:?}"
        );

        fs::remove_file(&lock).unwrap();
        make_dir_0700(&lock);
        let findings = fixture.inspect();
        assert!(
            findings
                .iter()
                .any(|f| f.contains("expected a regular profile file")),
            "{findings:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn doctor_rejects_invalid_ptc_owner_records() {
        let fixture = setup_ptc_profile();
        let session = fixture.ptc.join("session-1");
        make_dir_0700(&session);
        let store_file = session.join("store.jsonl");
        let bad_cases = [
            "{\"op\":\"set\",\"key\":\"a\",\"value\":1}\n{\"op\":\"owner\",\"path\":\"/tmp/s.jsonl\"}\n",
            "{\"op\":\"owner\",\"path\":\"/tmp/a.jsonl\"}\n{\"op\":\"owner\",\"path\":\"/tmp/b.jsonl\"}\n",
            "{\"op\":\"owner\",\"path\":\"relative/s.jsonl\"}\n",
            "{\"op\":\"owner\",\"path\":\"/tmp/s.jsonl\",\"extra\":true}\n",
        ];
        for body in bad_cases {
            write_file_0600(&store_file, body);
            let findings = fixture.inspect();
            assert!(
                findings
                    .iter()
                    .any(|f| f.contains("invalid PTC store JSONL")),
                "{body}: {findings:?}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn doctor_reports_ptc_in_use_when_lock_is_held_without_false_corruption() {
        let fixture = setup_ptc_profile();
        let session = fixture.ptc.join("session-1");
        make_dir_0700(&session);
        write_file_0600(
            &session.join("store.jsonl"),
            "{\"op\":\"set\",\"key\":\"a\"",
        );
        write_file_0600(&session.join(".store.tmp.99.1"), "partial");

        let lock_path = fixture.ptc.join(".lock");
        let held = tiechui_config::private::open_lock(&lock_path).unwrap();
        held.try_lock().unwrap();

        let findings = fixture.inspect();
        drop(held);
        assert!(
            findings.iter().any(|f| f.contains("currently in use")),
            "{findings:?}"
        );
        assert!(
            !findings
                .iter()
                .any(|f| f.contains("unexpected file") || f.contains("invalid PTC store JSONL")),
            "{findings:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn task_credential_and_project_task_files_pass_doctor_and_fail_on_bad_permissions() {
        use std::os::unix::fs::PermissionsExt;
        let fixture = setup_ptc_profile();
        let tasks_dir = fixture.profile.join("tasks");
        let run_dir = fixture.profile.join("run");
        make_dir_0700(&tasks_dir);
        make_dir_0700(&run_dir);
        let task_json = tasks_dir.join("abcd.json");
        let task_lock = tasks_dir.join(".abcd.lock");
        let cred_file = run_dir.join("task-session-s1.json");
        write_file_0600(
            &task_json,
            r#"{"format_version":1,"project_path":"/tmp/demo","next_number":1,"tasks":[]}"#,
        );
        write_file_0600(&task_lock, "");
        write_file_0600(&cred_file, r#"{"token":"SECRET_DO_NOT_LEAK"}"#);

        let findings = fixture.inspect();
        assert!(findings.is_empty(), "{findings:?}");

        fs::set_permissions(&cred_file, fs::Permissions::from_mode(0o644)).unwrap();
        fs::set_permissions(&task_json, fs::Permissions::from_mode(0o644)).unwrap();
        let findings = fixture.inspect();
        assert!(
            findings
                .iter()
                .any(|f| f.contains("task-session-s1.json") && f.contains("0600")),
            "{findings:?}"
        );
        assert!(
            findings
                .iter()
                .any(|f| f.contains("abcd.json") && f.contains("0600")),
            "{findings:?}"
        );
        assert!(
            !findings.iter().any(|f| f.contains("SECRET_DO_NOT_LEAK")),
            "doctor must not read or print credential content: {findings:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn claude_mcp_config_passes_doctor_at_0600_and_fails_on_bad_permissions() {
        use std::os::unix::fs::PermissionsExt;
        let fixture = setup_ptc_profile();
        let run_dir = fixture.profile.join("run");
        make_dir_0700(&run_dir);
        let mcp_file = run_dir.join("claude-mcp-sess1-123-1.json");
        write_file_0600(
            &mcp_file,
            r#"{"mcpServers":{"tiechui":{"type":"http","url":"http://127.0.0.1:9/mcp","headers":{"Authorization":"Bearer CLAUDE_SECRET_TOKEN"}}}}"#,
        );

        let findings = fixture.inspect();
        assert!(findings.is_empty(), "{findings:?}");

        fs::set_permissions(&mcp_file, fs::Permissions::from_mode(0o644)).unwrap();
        let findings = fixture.inspect();
        assert!(
            findings
                .iter()
                .any(|f| f.contains("claude-mcp-sess1-123-1.json") && f.contains("0600")),
            "{findings:?}"
        );
        assert!(
            !findings.iter().any(|f| f.contains("CLAUDE_SECRET_TOKEN")),
            "doctor must not read or print MCP bearer token: {findings:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn doctor_validates_bot_memory_state_and_lock_permissions_schema_and_symlinks() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let fixture = setup_ptc_profile();
        let bots_dir = fixture.profile.join("bots");
        let bot_dir = bots_dir.join("alpha");
        make_dir_0700(&bots_dir);
        make_dir_0700(&bot_dir);
        write_file_0600(
            &bot_dir.join("bot.json"),
            r#"{"id":"bot-1","name":"Alpha","slug":"alpha","avatar":null,"runtime":"chui","model":null,"thinking":null,"permission_mode":null,"chat_session_id":null,"created_at":1,"updated_at":1}"#,
        );
        let state_file = bot_dir.join(".memory-state.json");
        let lock_file = bot_dir.join(".memory.lock");
        let valid_state = r#"{"version":1,"cursors":{},"forgotten_facts":[]}"#;
        write_file_0600(&state_file, valid_state);
        write_file_0600(&lock_file, "");

        let findings = fixture.inspect();
        assert!(findings.is_empty(), "{findings:?}");

        fs::set_permissions(&state_file, fs::Permissions::from_mode(0o644)).unwrap();
        let findings = fixture.inspect();
        assert!(
            findings
                .iter()
                .any(|f| f.contains(".memory-state.json") && f.contains("0600")),
            "{findings:?}"
        );
        fs::set_permissions(&state_file, fs::Permissions::from_mode(0o600)).unwrap();

        fs::set_permissions(&lock_file, fs::Permissions::from_mode(0o644)).unwrap();
        let findings = fixture.inspect();
        assert!(
            findings
                .iter()
                .any(|f| f.contains(".memory.lock") && f.contains("0600")),
            "{findings:?}"
        );
        fs::set_permissions(&lock_file, fs::Permissions::from_mode(0o600)).unwrap();

        write_file_0600(&state_file, "{corrupt");
        let findings = fixture.inspect();
        assert!(
            findings
                .iter()
                .any(|f| f.contains(".memory-state.json") && f.contains("invalid")),
            "{findings:?}"
        );

        write_file_0600(
            &state_file,
            r#"{"version":1,"cursors":{},"forgotten_facts":[],"unknown":true}"#,
        );
        let findings = fixture.inspect();
        assert!(
            findings.iter().any(|f| f.contains(".memory-state.json")),
            "{findings:?}"
        );

        fs::remove_file(&state_file).unwrap();
        let outside = fixture.root.path().join("outside-memory-state.json");
        write_file_0600(&outside, valid_state);
        symlink(&outside, &state_file).unwrap();
        let findings = fixture.inspect();
        assert!(
            findings
                .iter()
                .any(|f| f.contains(".memory-state.json") && f.contains("symlink")),
            "{findings:?}"
        );
    }
}
