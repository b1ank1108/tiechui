//! Bounded MRU usage history for slash commands with atomic persistence.

use std::collections::VecDeque;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

pub const MAX_HISTORY: usize = 50;

const MAX_FILE_BYTES: u64 = 1024 * 1024;
const FILE_NAME: &str = "command-usage.json";

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

pub fn path_from_history(history: &Path) -> Option<PathBuf> {
    history.parent().map(|dir| dir.join(FILE_NAME))
}

#[derive(Debug, Default)]
pub struct CommandUsage {
    path: Option<PathBuf>,
    recent: VecDeque<String>,
}

impl CommandUsage {
    pub fn load(path: PathBuf) -> Self {
        let recent = read_recent(&path).unwrap_or_default();
        Self {
            path: Some(path),
            recent,
        }
    }

    pub fn record(&mut self, name: &str) {
        if name.is_empty() {
            return;
        }
        append_recent(&mut self.recent, name.to_owned());
        if let Some(path) = &self.path {
            let _ = write_atomically(path, &self.recent);
        }
    }

    /// Recency-weighted MRU score across the last `MAX_HISTORY` commands.
    /// Newer invocations weigh up to `MAX_HISTORY`, decaying linearly to 1 for the oldest slot.
    pub fn score(&self, name: &str) -> usize {
        let len = self.recent.len();
        self.recent
            .iter()
            .enumerate()
            .filter(|(_, entry)| entry.as_str() == name)
            .map(|(index, _)| {
                let age = len - 1 - index;
                MAX_HISTORY.saturating_sub(age).max(1)
            })
            .sum()
    }

    pub fn entries(&self) -> &VecDeque<String> {
        &self.recent
    }
}

fn append_recent(recent: &mut VecDeque<String>, name: String) {
    if recent.len() >= MAX_HISTORY {
        recent.drain(..=recent.len() - MAX_HISTORY);
    }
    recent.push_back(name);
}

fn is_readable_regular_file(meta: &fs::Metadata) -> bool {
    !meta.file_type().is_symlink() && meta.is_file() && meta.len() <= MAX_FILE_BYTES
}

fn parse_recent_file(file: File) -> io::Result<VecDeque<String>> {
    let mut recent: VecDeque<String> = match serde_json::from_reader(file) {
        Ok(recent) => recent,
        Err(error) if error.is_io() => return Err(error.into()),
        Err(_) => VecDeque::new(),
    };
    recent.drain(..recent.len().saturating_sub(MAX_HISTORY));
    Ok(recent)
}

fn read_recent(path: &Path) -> io::Result<VecDeque<String>> {
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(VecDeque::new()),
        Err(error) => return Err(error),
    };
    if !is_readable_regular_file(&meta) {
        return Ok(VecDeque::new());
    }
    parse_recent_file(File::open(path)?)
}

fn ensure_private_dir(parent: &Path) -> io::Result<()> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(parent)
}

fn create_private_temp(parent: &Path) -> io::Result<(PathBuf, File)> {
    let pid = std::process::id();
    for _ in 0..16 {
        let seq = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let temp = parent.join(format!(".{FILE_NAME}.{pid}.{seq}.tmp"));
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
        }
        match options.open(&temp) {
            Ok(file) => return Ok((temp, file)),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "could not allocate temporary command-usage file",
    ))
}

fn write_and_rename(mut file: File, bytes: &[u8], temp: &Path, path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(fs::Permissions::from_mode(0o600))?;
    }
    file.write_all(bytes)?;
    file.flush()?;
    drop(file);
    fs::rename(temp, path)
}

fn write_atomically(path: &Path, recent: &VecDeque<String>) -> io::Result<()> {
    if fs::symlink_metadata(path).is_ok_and(|meta| meta.file_type().is_symlink()) {
        return Err(io::Error::other("refusing to overwrite symlink"));
    }
    let parent = path
        .parent()
        .ok_or_else(|| io::Error::other("command-usage path has no parent"))?;
    ensure_private_dir(parent)?;
    let bytes = serde_json::to_vec(recent)?;
    let (temp, file) = create_private_temp(parent)?;
    let result = write_and_rename(file, &bytes, &temp, path);
    if result.is_err() {
        let _ = fs::remove_file(&temp);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn caps_history_at_fifty_and_ranks_by_recency_weighted_mru() {
        let mut usage = CommandUsage::default();
        for index in 0..60 {
            usage.record(&format!("cmd-{index}"));
        }
        assert_eq!(usage.entries().len(), MAX_HISTORY);
        assert_eq!(usage.score("cmd-0"), 0);
        assert_eq!(usage.score("cmd-9"), 0);
        assert!(usage.score("cmd-59") > usage.score("cmd-10"));

        let mut ranked = CommandUsage::default();
        ranked.record("help");
        ranked.record("status");
        ranked.record("status");
        assert!(ranked.score("status") > ranked.score("help"));
        assert!(ranked.score("help") > ranked.score("unused"));
        assert_eq!(ranked.score("unused"), 0);

        let mut tie = CommandUsage::default();
        tie.record("older");
        tie.record("newer");
        assert!(tie.score("newer") > tie.score("older"));
    }

    #[test]
    fn persists_atomically_reloads_and_sets_private_permissions() {
        let dir = tempfile::tempdir().unwrap();
        let history = dir.path().join("state/input-history.jsonl");
        let path = path_from_history(&history).unwrap();
        assert_eq!(path, dir.path().join("state/command-usage.json"));

        let mut usage = CommandUsage::load(path.clone());
        usage.record("status");
        usage.record("help");
        usage.record("status");

        let entries: Vec<_> = fs::read_dir(path.parent().unwrap())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(entries, vec!["command-usage.json"]);

        let reloaded = CommandUsage::load(path.clone());
        assert_eq!(
            reloaded
                .entries()
                .iter()
                .map(String::as_str)
                .collect::<Vec<_>>(),
            vec!["status", "help", "status"]
        );
        assert!(reloaded.score("status") > reloaded.score("help"));

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode(&path), 0o600);
            assert_eq!(mode(path.parent().unwrap()), 0o700);
        }
    }

    #[test]
    fn corrupt_file_falls_back_to_empty_and_recovers_on_next_record() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state/command-usage.json");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, b"{not valid json").unwrap();

        let mut usage = CommandUsage::load(path.clone());
        assert!(usage.entries().is_empty());
        usage.record("status");

        let reloaded = CommandUsage::load(path);
        assert_eq!(
            reloaded
                .entries()
                .iter()
                .map(String::as_str)
                .collect::<Vec<_>>(),
            vec!["status"]
        );
    }
}
