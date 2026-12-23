use std::collections::BTreeMap;
use std::fs;
use std::io::{self, ErrorKind, Write};
use std::path::{Path, PathBuf};

use serde_json::Value;
use sha2::{Digest, Sha256};
use tiechui_protocol::app::{BotGroupDiskRecord, BotGroupMessage};

use crate::ports::{clean_path, resolve_existing_prefix};
use crate::{Error, Result, fail};

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct FileRewriteStats {
    pub files_rewritten: usize,
    pub paths_rewritten: usize,
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct RewindRelocateReport {
    pub dirs_moved: usize,
    pub files_rewritten: usize,
    pub paths_rewritten: usize,
}

/// Rewrites absolute paths rooted at a previous `$TIECHUI_HOME` into the active `$TIECHUI_HOME`.
#[derive(Debug, Clone)]
pub struct PathRelocator {
    source_variants: Vec<String>,
    target_home: PathBuf,
    target_home_str: String,
    is_noop: bool,
}

impl PathRelocator {
    pub fn new(old_dir: &Path, new_home: &Path) -> Result<Self> {
        let cleaned_old = validate_old_dir(old_dir)?;
        let target_home = validate_and_canonicalize_target(new_home)?;
        let target_home_str = path_to_utf8(&target_home)?;
        let source_variants = build_source_variants(&cleaned_old)?;
        let is_noop = source_variants
            .iter()
            .any(|v| strip_path_prefix(&target_home_str, v).is_some_and(str::is_empty));
        if !is_noop
            && source_variants
                .iter()
                .any(|v| strip_path_prefix(&target_home_str, v).is_some())
        {
            return fail("target home directory must not be inside --from directory");
        }
        Ok(Self {
            source_variants,
            target_home,
            target_home_str,
            is_noop,
        })
    }

    pub fn target_home(&self) -> &Path {
        &self.target_home
    }

    pub fn is_noop(&self) -> bool {
        self.is_noop
    }

    pub fn rewrite_str(&self, raw: &str) -> Option<String> {
        if self.is_noop {
            return None;
        }
        rewrite_str_with_variants(raw, &self.source_variants, &self.target_home_str)
    }

    pub fn rewrite_path(&self, path: &Path) -> Option<PathBuf> {
        self.rewrite_str(path.to_str()?).map(PathBuf::from)
    }

    /// Precompute fallback `old_encoded_dir -> new_encoded_dir` mappings for known bot workspaces
    /// and legacy worktrees under `home`, so session paths referencing missing/deleted session
    /// directories (including long-path hashed names) still rewrite accurately.
    pub fn collect_known_session_dir_renames(
        &self,
        home: &Path,
        encode_bytes: impl Fn(&[u8]) -> String,
        encode_cwd_dir: impl Fn(&Path) -> String,
    ) -> BTreeMap<String, String> {
        let mut out = BTreeMap::new();
        if self.is_noop {
            return out;
        }
        self.collect_bot_dir_renames(home, &encode_bytes, &encode_cwd_dir, &mut out);
        self.collect_registry_dir_renames(home, &encode_bytes, &encode_cwd_dir, &mut out);
        out
    }

    fn collect_bot_dir_renames(
        &self,
        home: &Path,
        encode_bytes: &impl Fn(&[u8]) -> String,
        encode_cwd_dir: &impl Fn(&Path) -> String,
        out: &mut BTreeMap<String, String>,
    ) {
        let Ok(entries) = fs::read_dir(home.join("bots")) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(meta) = fs::symlink_metadata(&path) else {
                continue;
            };
            if meta.file_type().is_symlink() || !meta.is_dir() {
                continue;
            }
            let rel = Path::new("bots").join(entry.file_name());
            let new_dir = encode_cwd_dir(&self.target_home.join(&rel));
            self.insert_old_variant_mappings(&rel, &new_dir, encode_bytes, out);
        }
    }

    fn collect_registry_dir_renames(
        &self,
        home: &Path,
        encode_bytes: &impl Fn(&[u8]) -> String,
        encode_cwd_dir: &impl Fn(&Path) -> String,
        out: &mut BTreeMap<String, String>,
    ) {
        let Ok(bytes) = fs::read(home.join("worktrees").join("registry.json")) else {
            return;
        };
        let Ok(root) = serde_json::from_slice::<Value>(&bytes) else {
            return;
        };
        let Some(items) = root.get("worktrees").and_then(Value::as_array) else {
            return;
        };
        for item in items {
            let Some(old_path) = item.get("path").and_then(Value::as_str) else {
                continue;
            };
            let Some(new_path) = self.rewrite_str(old_path) else {
                continue;
            };
            let new_dir = encode_cwd_dir(Path::new(&new_path));
            let old_enc = encode_bytes(old_path.as_bytes());
            if old_enc != new_dir {
                out.insert(old_enc, new_dir.clone());
            }
            let stripped_new = crate::win_path::strip_windows_verbatim_str(&new_path);
            if let Ok(rel) = Path::new(stripped_new.as_str()).strip_prefix(&self.target_home) {
                self.insert_old_variant_mappings(rel, &new_dir, encode_bytes, out);
            }
        }
    }

    fn insert_old_variant_mappings(
        &self,
        rel: &Path,
        new_dir: &str,
        encode_bytes: &impl Fn(&[u8]) -> String,
        out: &mut BTreeMap<String, String>,
    ) {
        for variant in &self.source_variants {
            let old_path = Path::new(variant).join(rel);
            let old_enc = encode_bytes(old_path.as_os_str().as_encoded_bytes());
            if old_enc != new_dir {
                out.insert(old_enc, new_dir.to_owned());
            }
            #[cfg(windows)]
            if let Some(old_str) = old_path.to_str() {
                let verbatim = format_verbatim_target(old_str);
                let enc_v = encode_bytes(verbatim.as_bytes());
                if enc_v != new_dir {
                    out.insert(enc_v, new_dir.to_owned());
                }
            }
        }
    }
}

fn validate_old_dir(old_dir: &Path) -> Result<PathBuf> {
    if old_dir.as_os_str().is_empty() {
        return fail("--from must not be empty");
    }
    let abs = if old_dir.is_absolute() {
        old_dir.to_path_buf()
    } else {
        std::path::absolute(old_dir)?
    };
    let cleaned = clean_path(&abs);
    if is_fs_root(&cleaned) {
        return fail("--from must not be a filesystem root");
    }
    Ok(cleaned)
}

fn validate_and_canonicalize_target(new_home: &Path) -> Result<PathBuf> {
    if new_home.as_os_str().is_empty() {
        return fail("target home directory must not be empty");
    }
    let meta = fs::symlink_metadata(new_home).map_err(|err| {
        if err.kind() == ErrorKind::NotFound {
            Error(format!(
                "target home directory does not exist: {}",
                new_home.display()
            ))
        } else {
            Error(format!("{}: {err}", new_home.display()))
        }
    })?;
    if meta.file_type().is_symlink() {
        return fail(format!(
            "target home directory must not be a symlink: {}",
            new_home.display()
        ));
    }
    if !meta.is_dir() {
        return fail(format!(
            "target home path is not a directory: {}",
            new_home.display()
        ));
    }
    let canonical = clean_path(&new_home.canonicalize()?);
    if is_fs_root(&canonical) {
        return fail("target home directory must not be a filesystem root");
    }
    Ok(canonical)
}

fn is_fs_root(path: &Path) -> bool {
    path.as_os_str().is_empty() || path.parent().is_none()
}

fn path_to_utf8(path: &Path) -> Result<String> {
    path.to_str()
        .map(str::to_owned)
        .ok_or_else(|| Error(format!("non-UTF-8 path: {}", path.display())))
}

fn build_source_variants(cleaned_old: &Path) -> Result<Vec<String>> {
    let mut candidates = vec![cleaned_old.to_path_buf()];
    let resolved = resolve_existing_prefix(cleaned_old);
    candidates.push(resolved);

    #[cfg(target_os = "macos")]
    {
        let extra = collect_macos_alias_variants(&candidates);
        candidates.extend(extra);
    }

    let mut variants = Vec::new();
    for cand in candidates {
        let s = strip_trailing_separators(&path_to_utf8(&cand)?);
        if !s.is_empty() && !variants.iter().any(|existing| existing == &s) {
            variants.push(s);
        }
    }
    variants.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
    Ok(variants)
}

#[cfg(target_os = "macos")]
fn collect_macos_alias_variants(candidates: &[PathBuf]) -> Vec<PathBuf> {
    let mut extra = Vec::new();
    for cand in candidates {
        let Some(raw) = cand.to_str() else {
            continue;
        };
        for (private_root, alias_root) in [
            ("/private/tmp", "/tmp"),
            ("/private/var", "/var"),
            ("/private/etc", "/etc"),
        ] {
            if let Some(rest) = strip_path_prefix(raw, private_root)
                && fs::canonicalize(alias_root).is_ok_and(|c| c == Path::new(private_root))
            {
                extra.push(PathBuf::from(format!("{alias_root}{rest}")));
            }
        }
    }
    extra
}

fn strip_trailing_separators(raw: &str) -> String {
    if raw == "/" {
        return raw.to_owned();
    }
    let trimmed = raw.trim_end_matches(['/', '\\']);
    if trimmed.is_empty() {
        "/".to_owned()
    } else if trimmed.len() == 2 && trimmed.as_bytes()[1] == b':' {
        format!("{trimmed}\\")
    } else {
        trimmed.to_owned()
    }
}

fn rewrite_str_with_variants(
    raw: &str,
    source_variants: &[String],
    target_home: &str,
) -> Option<String> {
    let stripped = crate::win_path::strip_windows_verbatim_str(raw);
    let had_verbatim = stripped.len() != raw.len();
    let effective = stripped.as_str();
    let clean_target = strip_trailing_separators(target_home);
    let windows_target = crate::win_path::is_windows_absolute(&clean_target);
    for variant in source_variants {
        let clean_variant = strip_trailing_separators(variant);
        if let Some(rest) = strip_path_prefix(effective, &clean_variant) {
            let base = if had_verbatim {
                format_verbatim_target(&clean_target)
            } else {
                clean_target.clone()
            };
            let normalized_rest = if windows_target {
                rest.replace('/', "\\")
            } else {
                rest.to_owned()
            };
            let next = format!("{base}{normalized_rest}");
            return (next != raw).then_some(next);
        }
    }
    None
}

fn format_verbatim_target(target: &str) -> String {
    if let Some(unc) = target.strip_prefix(r"\\") {
        format!(r"\\?\UNC\{unc}")
    } else {
        format!(r"\\?\{target}")
    }
}

fn strip_path_prefix<'a>(candidate: &'a str, prefix: &str) -> Option<&'a str> {
    if prefix.is_empty() {
        return None;
    }
    let windows_style = cfg!(windows)
        || crate::win_path::is_windows_absolute(prefix)
        || crate::win_path::is_windows_absolute(candidate);
    if !windows_style {
        let rest = candidate.strip_prefix(prefix)?;
        return (rest.is_empty() || rest.starts_with('/') || rest.starts_with('\\'))
            .then_some(rest);
    }
    strip_windows_prefix(candidate, prefix)
}

fn strip_windows_prefix<'a>(candidate: &'a str, prefix: &str) -> Option<&'a str> {
    let mut cand_chars = candidate.char_indices().peekable();
    for p_ch in prefix.chars() {
        let (_, c_ch) = cand_chars.next()?;
        let sep_match = matches!(p_ch, '/' | '\\') && matches!(c_ch, '/' | '\\');
        if !sep_match && !c_ch.to_lowercase().eq(p_ch.to_lowercase()) {
            return None;
        }
    }
    let pos = cand_chars
        .peek()
        .map_or(candidate.len(), |&(byte_idx, _)| byte_idx);
    let rest = &candidate[pos..];
    (rest.is_empty() || rest.starts_with('/') || rest.starts_with('\\')).then_some(rest)
}

/// Rewrite `path` and `project_root` fields in `$TIECHUI_HOME/worktrees/registry.json`.
pub fn relocate_worktree_registry(
    home: &Path,
    relocator: &PathRelocator,
) -> Result<FileRewriteStats> {
    let reg_path = home.join("worktrees").join("registry.json");
    let Some(meta) = inspect_existing_regular_file(&reg_path)? else {
        return Ok(FileRewriteStats::default());
    };
    let bytes = fs::read(&reg_path)?;
    let mut root: Value = serde_json::from_slice(&bytes)
        .map_err(|e| Error(format!("{}: invalid JSON: {e}", reg_path.display())))?;
    let items = worktree_registry_items_mut(&reg_path, &mut root)?;
    let paths_rewritten = rewrite_worktree_registry_entries(items, relocator);
    if paths_rewritten == 0 {
        return Ok(FileRewriteStats::default());
    }
    let payload = serde_json::to_vec_pretty(&root)?;
    write_atomic_preserving_mode(&reg_path, &meta, &payload)?;
    Ok(FileRewriteStats {
        files_rewritten: 1,
        paths_rewritten,
    })
}

fn worktree_registry_items_mut<'a>(
    reg_path: &Path,
    root: &'a mut Value,
) -> Result<&'a mut Vec<Value>> {
    if root.get("version").and_then(Value::as_u64) != Some(1) {
        return fail(format!(
            "{}: invalid worktree registry schema",
            reg_path.display()
        ));
    }
    root.get_mut("worktrees")
        .and_then(Value::as_array_mut)
        .ok_or_else(|| {
            Error(format!(
                "{}: invalid worktree registry schema",
                reg_path.display()
            ))
        })
}

fn rewrite_worktree_registry_entries(items: &mut [Value], relocator: &PathRelocator) -> usize {
    let mut paths_rewritten = 0_usize;
    for item in items {
        let Some(obj) = item.as_object_mut() else {
            continue;
        };
        for key in ["path", "project_root"] {
            if let Some(current) = obj.get(key).and_then(Value::as_str)
                && let Some(next) = relocator.rewrite_str(current)
            {
                obj.insert(key.to_owned(), Value::String(next));
                paths_rewritten += 1;
            }
        }
    }
    paths_rewritten
}

/// Rewrite `session_path` fields in `$TIECHUI_HOME/bot-groups/*/group.json` (main & thread members)
/// and `$TIECHUI_HOME/bot-groups/*/{messages,thread-*}.jsonl` (message turns).
pub fn relocate_bot_groups(
    home: &Path,
    rewrite_session_path: &dyn Fn(&Path) -> Option<PathBuf>,
) -> Result<FileRewriteStats> {
    let root = home.join("bot-groups");
    if !ensure_existing_dir_if_present(&root)? {
        return Ok(FileRewriteStats::default());
    }
    let mut stats = FileRewriteStats::default();
    for group_dir in sorted_direct_subdirs(&root)? {
        let Some(slug) = group_dir.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let group_stats = relocate_single_bot_group(&group_dir, slug, rewrite_session_path)?;
        stats.files_rewritten += group_stats.files_rewritten;
        stats.paths_rewritten += group_stats.paths_rewritten;
    }
    Ok(stats)
}

fn relocate_single_bot_group(
    group_dir: &Path,
    slug: &str,
    rewrite_session_path: &dyn Fn(&Path) -> Option<PathBuf>,
) -> Result<FileRewriteStats> {
    let mut stats = FileRewriteStats::default();
    let json_rewritten =
        relocate_group_json(&group_dir.join("group.json"), slug, rewrite_session_path)?;
    if json_rewritten > 0 {
        stats.files_rewritten += 1;
        stats.paths_rewritten += json_rewritten;
    }

    for log_path in sorted_group_log_files(group_dir)? {
        let rewritten = relocate_group_log(&log_path, rewrite_session_path)?;
        if rewritten > 0 {
            stats.files_rewritten += 1;
            stats.paths_rewritten += rewritten;
        }
    }
    Ok(stats)
}

fn sorted_group_log_files(group_dir: &Path) -> Result<Vec<PathBuf>> {
    let mut log_files = Vec::new();
    for entry in fs::read_dir(group_dir)? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if is_bot_group_log_filename(name_str) {
            log_files.push(entry.path());
        }
    }
    log_files.sort();
    Ok(log_files)
}

fn is_bot_group_log_filename(name: &str) -> bool {
    name == "messages.jsonl" || (name.starts_with("thread-") && name.ends_with(".jsonl"))
}

fn read_group_disk_record(path: &Path, slug: &str) -> Result<BotGroupDiskRecord> {
    let bytes = fs::read(path)?;
    let disk: BotGroupDiskRecord = serde_json::from_slice(&bytes)
        .map_err(|e| Error(format!("{}: invalid group.json: {e}", path.display())))?;
    disk.validate(slug)
        .map_err(|e| Error(format!("{}: invalid group.json: {e}", path.display())))?;
    Ok(disk)
}

fn relocate_group_json(
    path: &Path,
    slug: &str,
    rewrite_session_path: &dyn Fn(&Path) -> Option<PathBuf>,
) -> Result<usize> {
    let Some(meta) = inspect_existing_regular_file(path)? else {
        return Ok(0);
    };
    let mut disk = read_group_disk_record(path, slug)?;
    let changed = rewrite_group_disk_paths(&mut disk, rewrite_session_path)?;
    if changed == 0 {
        return Ok(0);
    }
    disk.validate(slug).map_err(|e| {
        Error(format!(
            "{}: invalid group.json after rewrite: {e}",
            path.display()
        ))
    })?;
    let mut out = serde_json::to_vec_pretty(&disk)?;
    out.push(b'\n');
    write_atomic_preserving_mode(path, &meta, &out)?;
    Ok(changed)
}

fn rewrite_group_disk_paths(
    disk: &mut BotGroupDiskRecord,
    rewrite_session_path: &dyn Fn(&Path) -> Option<PathBuf>,
) -> Result<usize> {
    let mut changed = 0_usize;
    for member in &mut disk.members {
        changed += rewrite_member_session_path(&mut member.session_path, rewrite_session_path)?;
    }
    for thread in &mut disk.threads {
        for member in &mut thread.members {
            changed += rewrite_member_session_path(&mut member.session_path, rewrite_session_path)?;
        }
    }
    Ok(changed)
}

fn relocate_group_log(
    path: &Path,
    rewrite_session_path: &dyn Fn(&Path) -> Option<PathBuf>,
) -> Result<usize> {
    let Some(meta) = inspect_existing_regular_file(path)? else {
        return Ok(0);
    };
    let raw = fs::read(path)?;
    if raw.is_empty() {
        return Ok(0);
    }
    let mut out = Vec::with_capacity(raw.len());
    let mut changed = 0_usize;
    for slice in split_lines_preserving_endings(&raw) {
        changed += rewrite_group_log_line(path, slice, rewrite_session_path, &mut out)?;
    }
    if changed == 0 {
        return Ok(0);
    }
    write_atomic_preserving_mode(path, &meta, &out)?;
    Ok(changed)
}

fn rewrite_group_log_line(
    path: &Path,
    slice: &[u8],
    rewrite_session_path: &dyn Fn(&Path) -> Option<PathBuf>,
    out: &mut Vec<u8>,
) -> Result<usize> {
    let (body, ending) = split_line_ending(slice);
    if body.iter().all(u8::is_ascii_whitespace) {
        out.extend_from_slice(slice);
        return Ok(0);
    }
    let mut msg: BotGroupMessage = serde_json::from_slice(body).map_err(|e| {
        Error(format!(
            "{}: invalid bot group message: {e}",
            path.display()
        ))
    })?;
    let mut line_changed = 0_usize;
    for turn in &mut msg.turns {
        line_changed += rewrite_member_session_path(&mut turn.session_path, rewrite_session_path)?;
    }
    if line_changed > 0 {
        let serialized = serde_json::to_vec(&msg)?;
        out.extend_from_slice(&serialized);
        out.extend_from_slice(ending);
    } else {
        out.extend_from_slice(slice);
    }
    Ok(line_changed)
}

fn rewrite_member_session_path(
    slot: &mut String,
    rewrite_session_path: &dyn Fn(&Path) -> Option<PathBuf>,
) -> Result<usize> {
    let Some(next) = rewrite_session_path(Path::new(slot.as_str())) else {
        return Ok(0);
    };
    let next_str = path_to_utf8(&next)?;
    if next_str == *slot {
        return Ok(0);
    }
    *slot = next_str;
    Ok(1)
}

fn split_lines_preserving_endings(bytes: &[u8]) -> Vec<&[u8]> {
    let mut lines = Vec::new();
    let mut start = 0;
    for (idx, &b) in bytes.iter().enumerate() {
        if b == b'\n' {
            lines.push(&bytes[start..=idx]);
            start = idx + 1;
        }
    }
    if start < bytes.len() {
        lines.push(&bytes[start..]);
    }
    lines
}

fn split_line_ending(line: &[u8]) -> (&[u8], &[u8]) {
    if let Some(body) = line.strip_suffix(b"\r\n") {
        (body, b"\r\n")
    } else if let Some(body) = line.strip_suffix(b"\n") {
        (body, b"\n")
    } else {
        (line, b"")
    }
}

/// Rewrite `root` in `$TIECHUI_HOME/state/rewind/*/*/manifest.json` and move session directories
/// when their workspace parent directory matches the `RewindStore` SHA-256 root hash prefix.
pub fn relocate_rewind_manifests(
    home: &Path,
    relocator: &PathRelocator,
) -> Result<RewindRelocateReport> {
    let rewind_root = home.join("state").join("rewind");
    if !ensure_existing_dir_if_present(&rewind_root)? {
        return Ok(RewindRelocateReport::default());
    }
    let mut report = RewindRelocateReport::default();
    for ws_dir in sorted_direct_subdirs(&rewind_root)? {
        relocate_rewind_workspace_dir(&rewind_root, &ws_dir, relocator, &mut report)?;
    }
    Ok(report)
}

fn relocate_rewind_workspace_dir(
    rewind_root: &Path,
    ws_dir: &Path,
    relocator: &PathRelocator,
    report: &mut RewindRelocateReport,
) -> Result<()> {
    let ws_meta = fs::symlink_metadata(ws_dir)?;
    let ws_name = ws_dir
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or_default()
        .to_owned();
    let pending_moves = collect_pending_rewind_moves(ws_dir, &ws_name, relocator, report)?;
    if pending_moves.is_empty() {
        return Ok(());
    }
    for (sess_dir, new_ws_name) in pending_moves {
        move_rewind_session_dir(rewind_root, &ws_meta, &sess_dir, &new_ws_name)?;
        report.dirs_moved += 1;
    }
    cleanup_empty_rewind_workspace_dir(ws_dir)?;
    Ok(())
}

fn collect_pending_rewind_moves(
    ws_dir: &Path,
    ws_name: &str,
    relocator: &PathRelocator,
    report: &mut RewindRelocateReport,
) -> Result<Vec<(PathBuf, String)>> {
    let mut pending_moves = Vec::new();
    for sess_dir in sorted_direct_subdirs(ws_dir)? {
        let manifest_path = sess_dir.join("manifest.json");
        if let Some(new_ws) = relocate_single_manifest(&manifest_path, ws_name, relocator, report)?
        {
            pending_moves.push((sess_dir, new_ws));
        }
    }
    Ok(pending_moves)
}

fn relocate_single_manifest(
    manifest_path: &Path,
    ws_name: &str,
    relocator: &PathRelocator,
    report: &mut RewindRelocateReport,
) -> Result<Option<String>> {
    let Some(meta) = inspect_existing_regular_file(manifest_path)? else {
        return Ok(None);
    };
    let mut val = read_manifest_json(manifest_path)?;
    let Some((old_root, final_root)) = rewrite_manifest_root(&mut val, relocator) else {
        return Ok(None);
    };
    let encoded = serde_json::to_vec(&val)?;
    write_atomic_preserving_mode(manifest_path, &meta, &encoded)?;
    report.files_rewritten += 1;
    report.paths_rewritten += 1;
    Ok(relocated_workspace_hash(ws_name, &old_root, &final_root))
}

fn read_manifest_json(manifest_path: &Path) -> Result<Value> {
    let bytes = fs::read(manifest_path)?;
    let val: Value = serde_json::from_slice(&bytes).map_err(|e| {
        Error(format!(
            "{}: invalid manifest JSON: {e}",
            manifest_path.display()
        ))
    })?;
    if !val.is_object() {
        return fail(format!(
            "{}: manifest must be a JSON object",
            manifest_path.display()
        ));
    }
    Ok(val)
}

fn rewrite_manifest_root(val: &mut Value, relocator: &PathRelocator) -> Option<(String, String)> {
    let obj = val.as_object_mut()?;
    let old_root = obj.get("root").and_then(Value::as_str)?.to_owned();
    let rewritten = relocator.rewrite_str(&old_root)?;
    let final_root = canonicalize_if_exists(&rewritten);
    if final_root == old_root {
        return None;
    }
    obj.insert("root".to_owned(), Value::String(final_root.clone()));
    Some((old_root, final_root))
}

fn relocated_workspace_hash(ws_name: &str, old_root: &str, final_root: &str) -> Option<String> {
    if ws_name != rewind_root_hash(old_root.as_bytes()) {
        return None;
    }
    let new_ws = rewind_root_hash(final_root.as_bytes());
    (new_ws != ws_name).then_some(new_ws)
}

fn canonicalize_if_exists(path_str: &str) -> String {
    let path = Path::new(path_str);
    fs::canonicalize(path)
        .ok()
        .and_then(|canon| canon.to_str().map(str::to_owned))
        .unwrap_or_else(|| path_str.to_owned())
}

fn rewind_root_hash(bytes: &[u8]) -> String {
    let full = format!("{:x}", Sha256::digest(bytes));
    full[..24].to_owned()
}

fn move_rewind_session_dir(
    rewind_root: &Path,
    src_ws_meta: &fs::Metadata,
    sess_dir: &Path,
    new_ws_name: &str,
) -> Result<()> {
    let sess_name = sess_dir.file_name().ok_or_else(|| {
        Error(format!(
            "missing session dir name for {}",
            sess_dir.display()
        ))
    })?;
    let target_ws_dir = rewind_root.join(new_ws_name);
    ensure_dir_with_mode(&target_ws_dir, src_ws_meta)?;
    let target_sess_dir = target_ws_dir.join(sess_name);
    if fs::symlink_metadata(&target_sess_dir).is_ok() {
        return fail(format!(
            "cannot move rewind session directory: {} already exists",
            target_sess_dir.display()
        ));
    }
    #[expect(
        clippy::disallowed_methods,
        reason = "relocating rewind session directory to new workspace hash"
    )]
    fs::rename(sess_dir, &target_sess_dir)?;
    sync_dir(&target_ws_dir)?;
    sync_dir(rewind_root)?;
    Ok(())
}

fn cleanup_empty_rewind_workspace_dir(ws_dir: &Path) -> Result<()> {
    let mut only_lock = true;
    let mut has_lock = false;
    for entry in fs::read_dir(ws_dir)? {
        let entry = entry?;
        if entry.file_name() == "writer.lock" && entry.file_type()?.is_file() {
            has_lock = true;
        } else {
            only_lock = false;
            break;
        }
    }
    if !only_lock {
        return Ok(());
    }
    if has_lock {
        let _ = fs::remove_file(ws_dir.join("writer.lock"));
    }
    let _ = fs::remove_dir(ws_dir);
    Ok(())
}

fn ensure_dir_with_mode(dir: &Path, src_meta: &fs::Metadata) -> Result<()> {
    match fs::symlink_metadata(dir) {
        Ok(meta) if meta.file_type().is_symlink() || !meta.is_dir() => {
            return fail(format!(
                "{} exists and is not a regular directory",
                dir.display()
            ));
        }
        Ok(_) => return Ok(()),
        Err(err) if err.kind() == ErrorKind::NotFound => {}
        Err(err) => return Err(err.into()),
    }
    fs::create_dir(dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = src_meta.permissions().mode() & 0o7777;
        fs::set_permissions(dir, fs::Permissions::from_mode(mode))?;
    }
    #[cfg(not(unix))]
    let _ = src_meta;
    Ok(())
}

fn ensure_existing_dir_if_present(path: &Path) -> Result<bool> {
    match fs::symlink_metadata(path) {
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(false),
        Err(err) => Err(err.into()),
        Ok(meta) if meta.file_type().is_symlink() || !meta.is_dir() => {
            fail(format!("{} must be a regular directory", path.display()))
        }
        Ok(_) => Ok(true),
    }
}

fn sorted_direct_subdirs(dir: &Path) -> Result<Vec<PathBuf>> {
    let mut out = Vec::new();
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        let meta = fs::symlink_metadata(&path)?;
        if meta.file_type().is_symlink() {
            return fail(format!("refusing to traverse symlink {}", path.display()));
        }
        if meta.is_dir() {
            out.push(path);
        }
    }
    out.sort();
    Ok(out)
}

fn inspect_existing_regular_file(path: &Path) -> Result<Option<fs::Metadata>> {
    match fs::symlink_metadata(path) {
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err.into()),
        Ok(meta) if meta.file_type().is_symlink() || !meta.is_file() => {
            fail(format!("{} must be a regular file", path.display()))
        }
        Ok(meta) => Ok(Some(meta)),
    }
}

fn write_atomic_preserving_mode(target: &Path, meta: &fs::Metadata, bytes: &[u8]) -> Result<()> {
    let parent = target
        .parent()
        .ok_or_else(|| Error(format!("missing parent for {}", target.display())))?;
    tiechui_config::private::write_atomic_preserving_metadata(target, meta, |file| {
        file.write_all(bytes)
    })?;
    sync_dir(parent)?;
    Ok(())
}

fn sync_dir(dir: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        fs::File::open(dir)?.sync_all()?;
    }
    #[cfg(not(unix))]
    let _ = dir;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::rewrite_str_with_variants;

    #[test]
    fn relocate_path_matcher_enforces_boundaries_trailing_slashes_and_windows_separators() {
        let variants = vec!["/old/home".to_owned()];
        assert_eq!(
            rewrite_str_with_variants("/old/home", &variants, "/new/home/").as_deref(),
            Some("/new/home")
        );
        assert_eq!(
            rewrite_str_with_variants("/old/home/bots/a", &variants, "/new/home").as_deref(),
            Some("/new/home/bots/a")
        );
        assert_eq!(
            rewrite_str_with_variants("/old/home2/bots/a", &variants, "/new/home"),
            None
        );
        assert_eq!(
            rewrite_str_with_variants("/old/home-backup", &variants, "/new/home"),
            None
        );
        assert_eq!(
            rewrite_str_with_variants("/unrelated/path", &variants, "/new/home"),
            None
        );

        let win_variants = vec![r"C:\Users\Alice\.tiechui".to_owned()];
        assert_eq!(
            rewrite_str_with_variants(
                "c:/users/ALICE/.tiechui/bots/alpha",
                &win_variants,
                r"D:\TiechuiData\",
            )
            .as_deref(),
            Some(r"D:\TiechuiData\bots\alpha")
        );
        assert_eq!(
            rewrite_str_with_variants(
                r"\\?\C:\Users\Alice\.tiechui\worktrees\p\wt",
                &win_variants,
                r"D:\TiechuiData",
            )
            .as_deref(),
            Some(r"\\?\D:\TiechuiData\worktrees\p\wt")
        );
        assert_eq!(
            rewrite_str_with_variants(
                r"C:\Users\Alice\.tiechui2\bots\alpha",
                &win_variants,
                r"D:\TiechuiData",
            ),
            None
        );

        let unc_variants = vec![r"\\fileserver\share\old-home".to_owned()];
        assert_eq!(
            rewrite_str_with_variants(
                r"\\?\UNC\FileServer\Share\Old-Home\bots\a",
                &unc_variants,
                r"\\fileserver\share\new-home",
            )
            .as_deref(),
            Some(r"\\?\UNC\fileserver\share\new-home\bots\a")
        );
    }
}
