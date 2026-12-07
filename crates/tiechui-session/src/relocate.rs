use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use crate::SessionError;
use crate::storage::{encode_cwd_bytes, encode_cwd_dir_name, parse_header};

static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct SessionRelocateReport {
    pub dirs_renamed: usize,
    pub files_rewritten: usize,
    pub paths_rewritten: usize,
    pub dir_renames: BTreeMap<String, String>,
}

struct TempFileGuard {
    path: PathBuf,
    armed: bool,
}

impl TempFileGuard {
    fn new(path: PathBuf) -> Self {
        Self { path, armed: true }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        if self.armed {
            let _ = fs::remove_file(&self.path);
        }
    }
}

/// Rewrite a session file path under the old home into its relocated location under `new_home`,
/// updating both the home prefix and the encoded `sessions/<cwd>` directory segment when needed.
pub fn rewrite_session_file_path(
    path: &Path,
    new_home: &Path,
    rewrite_path: &dyn Fn(&Path) -> Option<PathBuf>,
    dir_renames: &BTreeMap<String, String>,
) -> Option<PathBuf> {
    let rewritten = rewrite_path(path)?;
    let updated = rewrite_sessions_segment(&rewritten, new_home, rewrite_path, dir_renames)
        .unwrap_or(rewritten);
    (updated != path).then_some(updated)
}

fn strip_windows_verbatim(path: &Path) -> (PathBuf, bool) {
    #[cfg(windows)]
    if let Some(raw) = path.to_str() {
        if let Some(unc) = raw
            .strip_prefix(r"\\?\UNC\")
            .or_else(|| raw.strip_prefix(r"\\?\unc\"))
        {
            return (PathBuf::from(format!(r"\\{unc}")), true);
        }
        if let Some(rest) = raw.strip_prefix(r"\\?\") {
            let b = rest.as_bytes();
            if b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':' {
                return (PathBuf::from(rest), true);
            }
        }
    }
    (path.to_path_buf(), false)
}

#[cfg(windows)]
fn prepend_windows_verbatim(path: &Path) -> PathBuf {
    if let Some(raw) = path.to_str() {
        if let Some(unc) = raw.strip_prefix(r"\\") {
            return PathBuf::from(format!(r"\\?\UNC\{unc}"));
        }
        return PathBuf::from(format!(r"\\?\{raw}"));
    }
    path.to_path_buf()
}

fn rewrite_sessions_segment(
    rewritten: &Path,
    new_home: &Path,
    rewrite_path: &dyn Fn(&Path) -> Option<PathBuf>,
    dir_renames: &BTreeMap<String, String>,
) -> Option<PathBuf> {
    let (stripped_rewritten, had_verbatim) = strip_windows_verbatim(rewritten);
    let (stripped_home, _) = strip_windows_verbatim(new_home);
    let rel = stripped_rewritten.strip_prefix(&stripped_home).ok()?;
    let mut comps = rel.components();
    match comps.next()? {
        Component::Normal(name) if name == "sessions" => {}
        _ => return None,
    }
    let dir_name = match comps.next()? {
        Component::Normal(name) => name.to_str()?,
        _ => return None,
    };
    let rest: PathBuf = comps.collect();
    if rest.as_os_str().is_empty() {
        return None;
    }
    let next_dir = dir_renames.get(dir_name).cloned().or_else(|| {
        let decoded = decode_unhashed_cwd(dir_name)?;
        let next_cwd = rewrite_path(&decoded)?;
        Some(encode_cwd_dir_name(&next_cwd))
    })?;
    if next_dir == dir_name {
        return None;
    }
    #[cfg(windows)]
    let base = if had_verbatim {
        prepend_windows_verbatim(&stripped_home)
    } else {
        stripped_home
    };
    #[cfg(not(windows))]
    let base = {
        let _ = had_verbatim;
        stripped_home
    };
    Some(base.join("sessions").join(next_dir).join(rest))
}

fn decode_unhashed_cwd(encoded: &str) -> Option<PathBuf> {
    let bytes = encoded.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len() {
                return None;
            }
            let hi = hex_nibble(bytes[i + 1])?;
            let lo = hex_nibble(bytes[i + 2])?;
            decoded.push((hi << 4) | lo);
            i += 3;
        } else {
            decoded.push(bytes[i]);
            i += 1;
        }
    }
    if encode_cwd_bytes(&decoded) != encoded {
        return None;
    }
    let text = std::str::from_utf8(&decoded).ok()?;
    let path = PathBuf::from(text);
    path.is_absolute().then_some(path)
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Rename `sessions/<encoded-cwd>` directories whose `cwd` falls under the old home and
/// atomically rewrite line 1 (`cwd`, `parent_session`) of every `.jsonl` file under `sessions/`.
pub fn relocate_sessions(
    home: &Path,
    rewrite_path: &dyn Fn(&Path) -> Option<PathBuf>,
    extra_dir_renames: &BTreeMap<String, String>,
) -> Result<SessionRelocateReport, SessionError> {
    let sessions_root = home.join("sessions");
    match fs::symlink_metadata(&sessions_root) {
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            return Ok(SessionRelocateReport::default());
        }
        Err(err) => return Err(SessionError::new(&sessions_root, err)),
        Ok(meta) if meta.file_type().is_symlink() || !meta.is_dir() => {
            return Err(SessionError::new(
                &sessions_root,
                "sessions path must be a regular directory",
            ));
        }
        Ok(_) => {}
    }

    let mut report = SessionRelocateReport::default();
    let planned = plan_all_dir_renames(&sessions_root, rewrite_path)?;
    for (old_name, new_name) in &planned {
        rename_or_merge_dir(&sessions_root, old_name, new_name)?;
        report.dirs_renamed += 1;
        report
            .dir_renames
            .insert(old_name.clone(), new_name.clone());
    }

    let mut combined_renames = extra_dir_renames.clone();
    combined_renames.extend(
        report
            .dir_renames
            .iter()
            .map(|(k, v)| (k.clone(), v.clone())),
    );

    for dir_path in sorted_session_subdirs(&sessions_root)? {
        for jsonl_path in sorted_jsonl_files(&dir_path)? {
            let rewritten =
                relocate_session_jsonl(&jsonl_path, home, rewrite_path, &combined_renames)?;
            if rewritten > 0 {
                report.files_rewritten += 1;
                report.paths_rewritten += rewritten;
            }
        }
    }

    Ok(report)
}

fn sorted_session_subdirs(sessions_root: &Path) -> Result<Vec<PathBuf>, SessionError> {
    let mut dirs = Vec::new();
    for entry in fs::read_dir(sessions_root).map_err(|e| SessionError::new(sessions_root, e))? {
        let entry = entry.map_err(|e| SessionError::new(sessions_root, e))?;
        let path = entry.path();
        let meta = fs::symlink_metadata(&path).map_err(|e| SessionError::new(&path, e))?;
        if meta.file_type().is_symlink() {
            return Err(SessionError::new(
                &path,
                "refusing to relocate symlink inside sessions directory",
            ));
        }
        if meta.is_dir() {
            dirs.push(path);
        }
    }
    dirs.sort();
    Ok(dirs)
}

fn sorted_jsonl_files(dir_path: &Path) -> Result<Vec<PathBuf>, SessionError> {
    let mut files = Vec::new();
    for entry in fs::read_dir(dir_path).map_err(|e| SessionError::new(dir_path, e))? {
        let entry = entry.map_err(|e| SessionError::new(dir_path, e))?;
        let path = entry.path();
        if path.extension().is_none_or(|ext| ext != "jsonl") {
            continue;
        }
        let meta = fs::symlink_metadata(&path).map_err(|e| SessionError::new(&path, e))?;
        if meta.file_type().is_symlink() {
            return Err(SessionError::new(
                &path,
                "refusing to relocate symlink session file",
            ));
        }
        if meta.is_file() {
            files.push(path);
        }
    }
    files.sort();
    Ok(files)
}

fn plan_all_dir_renames(
    sessions_root: &Path,
    rewrite_path: &dyn Fn(&Path) -> Option<PathBuf>,
) -> Result<Vec<(String, String)>, SessionError> {
    let mut planned = Vec::new();
    for dir_path in sorted_session_subdirs(sessions_root)? {
        let Some(old_name) = dir_path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if let Some(new_name) = plan_single_dir_rename(&dir_path, old_name, rewrite_path)? {
            planned.push((old_name.to_owned(), new_name));
        }
    }
    Ok(planned)
}

fn plan_single_dir_rename(
    dir_path: &Path,
    old_name: &str,
    rewrite_path: &dyn Fn(&Path) -> Option<PathBuf>,
) -> Result<Option<String>, SessionError> {
    let jsonl_files = sorted_jsonl_files(dir_path)?;
    if jsonl_files.is_empty() {
        return Ok(decode_unhashed_cwd(old_name)
            .and_then(|cwd| rewrite_path(&cwd))
            .map(|next| encode_cwd_dir_name(&next))
            .filter(|next| next != old_name));
    }

    let mut target: Option<String> = None;
    let mut saw_unrelocated = false;
    for file_path in &jsonl_files {
        let file = File::open(file_path).map_err(|e| SessionError::new(file_path, e))?;
        let mut reader = BufReader::new(file);
        let mut first_line = Vec::new();
        reader
            .read_until(b'\n', &mut first_line)
            .map_err(|e| SessionError::at_line(file_path, 1, e))?;
        let header = parse_header(file_path, &first_line)?;
        match rewrite_path(&header.cwd) {
            Some(next_cwd) => {
                let encoded = encode_cwd_dir_name(&next_cwd);
                if let Some(prev) = &target
                    && prev != &encoded
                {
                    return Err(SessionError::new(
                        dir_path,
                        format!("conflicting relocated session targets: {prev} vs {encoded}"),
                    ));
                }
                target = Some(encoded);
            }
            None => {
                saw_unrelocated = true;
            }
        }
    }
    if target.is_some() && saw_unrelocated {
        return Err(SessionError::new(
            dir_path,
            "session directory mixes relocated and unrelated cwds",
        ));
    }
    Ok(target.filter(|next| next != old_name))
}

fn rename_or_merge_dir(
    sessions_root: &Path,
    old_name: &str,
    new_name: &str,
) -> Result<(), SessionError> {
    let old_path = sessions_root.join(old_name);
    let new_path = sessions_root.join(new_name);
    match fs::symlink_metadata(&new_path) {
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            fs::rename(&old_path, &new_path).map_err(|e| SessionError::new(&old_path, e))?;
        }
        Err(err) => return Err(SessionError::new(&new_path, err)),
        Ok(meta) => {
            if is_same_dir_entry(&old_path, &new_path, old_name, new_name)? {
                two_step_rename_dir(sessions_root, &old_path, &new_path)?;
            } else {
                if meta.file_type().is_symlink() || !meta.is_dir() {
                    return Err(SessionError::new(
                        &new_path,
                        "relocation target exists and is not a regular directory",
                    ));
                }
                merge_dir_entries(&old_path, &new_path)?;
            }
        }
    }
    sync_dir(sessions_root).map_err(|e| SessionError::new(sessions_root, e))
}

fn is_same_dir_entry(
    old_path: &Path,
    new_path: &Path,
    old_name: &str,
    new_name: &str,
) -> Result<bool, SessionError> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let _ = (old_name, new_name);
        let a = fs::symlink_metadata(old_path).map_err(|e| SessionError::new(old_path, e))?;
        let b = fs::symlink_metadata(new_path).map_err(|e| SessionError::new(new_path, e))?;
        Ok(a.dev() == b.dev() && a.ino() == b.ino())
    }
    #[cfg(not(unix))]
    {
        let _ = (old_path, new_path);
        Ok(old_name.eq_ignore_ascii_case(new_name))
    }
}

fn two_step_rename_dir(
    sessions_root: &Path,
    old_path: &Path,
    new_path: &Path,
) -> Result<(), SessionError> {
    let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let staging = sessions_root.join(format!(".relocate-dir-{}-{seq}", std::process::id()));
    fs::rename(old_path, &staging).map_err(|e| SessionError::new(old_path, e))?;
    if let Err(err) = fs::rename(&staging, new_path) {
        let _ = fs::rename(&staging, old_path);
        return Err(SessionError::new(new_path, err));
    }
    Ok(())
}

fn merge_dir_entries(src_dir: &Path, dst_dir: &Path) -> Result<(), SessionError> {
    let mut entries: Vec<_> = fs::read_dir(src_dir)
        .map_err(|e| SessionError::new(src_dir, e))?
        .collect::<Result<_, _>>()
        .map_err(|e| SessionError::new(src_dir, e))?;
    entries.sort_by_key(fs::DirEntry::file_name);
    for entry in &entries {
        let target = dst_dir.join(entry.file_name());
        if fs::symlink_metadata(&target).is_ok() {
            return Err(SessionError::new(
                &target,
                "cannot merge session directory: destination entry already exists",
            ));
        }
    }
    for entry in entries {
        let from = entry.path();
        let to = dst_dir.join(entry.file_name());
        fs::rename(&from, &to).map_err(|e| SessionError::new(&from, e))?;
    }
    fs::remove_dir(src_dir).map_err(|e| SessionError::new(src_dir, e))
}

fn relocate_session_jsonl(
    file_path: &Path,
    home: &Path,
    rewrite_path: &dyn Fn(&Path) -> Option<PathBuf>,
    dir_renames: &BTreeMap<String, String>,
) -> Result<usize, SessionError> {
    let meta = fs::symlink_metadata(file_path).map_err(|e| SessionError::new(file_path, e))?;
    let file = File::open(file_path).map_err(|e| SessionError::new(file_path, e))?;
    let mut reader = BufReader::new(file);
    let mut first_line = Vec::new();
    reader
        .read_until(b'\n', &mut first_line)
        .map_err(|e| SessionError::at_line(file_path, 1, e))?;
    let line_ending: &[u8] = if first_line.ends_with(b"\r\n") {
        b"\r\n"
    } else if first_line.ends_with(b"\n") {
        b"\n"
    } else {
        b""
    };

    let mut header = parse_header(file_path, &first_line)?;
    let mut rewritten = 0_usize;
    if let Some(new_cwd) = rewrite_path(&header.cwd)
        && new_cwd != header.cwd
    {
        header.cwd = new_cwd;
        rewritten += 1;
    }
    if let Some(parent) = &header.parent_session
        && let Some(new_parent) = rewrite_session_file_path(parent, home, rewrite_path, dir_renames)
        && new_parent != *parent
    {
        header.parent_session = Some(new_parent);
        rewritten += 1;
    }
    if rewritten == 0 {
        return Ok(0);
    }

    let mut header_bytes =
        serde_json::to_vec(&header).map_err(|e| SessionError::new(file_path, e))?;
    header_bytes.extend_from_slice(line_ending);
    atomic_rewrite_with_tail(file_path, &meta, &header_bytes, reader)?;
    Ok(rewritten)
}

fn atomic_rewrite_with_tail(
    file_path: &Path,
    meta: &fs::Metadata,
    header_bytes: &[u8],
    mut reader: BufReader<File>,
) -> Result<(), SessionError> {
    let parent = file_path
        .parent()
        .ok_or_else(|| SessionError::new(file_path, "missing parent directory"))?;
    let name = file_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("session");
    let (tmp_path, mut tmp_file) = create_temp_preserving_mode(parent, name, meta)
        .map_err(|e| SessionError::new(file_path, e))?;
    let mut guard = TempFileGuard::new(tmp_path.clone());

    tmp_file
        .write_all(header_bytes)
        .and_then(|()| io::copy(&mut reader, &mut tmp_file).map(|_| ()))
        .and_then(|()| tmp_file.sync_all())
        .map_err(|e| SessionError::new(file_path, e))?;
    drop(tmp_file);
    drop(reader);
    fs::rename(&tmp_path, file_path).map_err(|e| SessionError::new(file_path, e))?;
    guard.disarm();
    sync_dir(parent).map_err(|e| SessionError::new(parent, e))
}

fn create_temp_preserving_mode(
    dir: &Path,
    file_name: &str,
    meta: &fs::Metadata,
) -> io::Result<(PathBuf, File)> {
    let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_path = dir.join(format!(
        ".{file_name}.relocate.tmp.{}.{seq}",
        std::process::id()
    ));
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    let mode = {
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        let mode = meta.permissions().mode() & 0o7777;
        options.mode(mode);
        mode
    };
    let file = options.open(&tmp_path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(fs::Permissions::from_mode(mode))?;
    }
    #[cfg(not(unix))]
    {
        if meta.permissions().readonly() {
            let mut perms = file.metadata()?.permissions();
            perms.set_readonly(true);
            file.set_permissions(perms)?;
        }
    }
    Ok((tmp_path, file))
}

fn sync_dir(dir: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        File::open(dir)?.sync_all()?;
    }
    #[cfg(not(unix))]
    let _ = dir;
    Ok(())
}
