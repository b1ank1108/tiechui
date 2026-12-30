use std::collections::{HashMap, HashSet};
use std::io::{ErrorKind, Read};
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex};

use ignore::gitignore::{Gitignore, GitignoreBuilder, Glob as IgnoreGlob};
use ignore::{Match, WalkBuilder};
use sha2::{Digest, Sha256};
use tiechui_protocol::workspace::{FileContent, FileEntry, FileTree, WriteResult};

use crate::{Result, fail};

const MAX_ENTRIES: usize = 20_000;
const MAX_READ: u64 = 10 << 20;
pub(crate) const MAX_GIT_MARKER_BYTES: usize = 4 * 1024;

pub(crate) fn read_bounded_no_follow(path: &Path, max_bytes: usize) -> std::io::Result<String> {
    let (file, stat) = tiechui_config::private::open_regular_read_nonblocking(path)?;
    let limit = max_bytes as u64;
    let too_large = || {
        std::io::Error::new(
            ErrorKind::InvalidData,
            format!("file exceeds {max_bytes} byte limit"),
        )
    };
    if stat.size > limit {
        return Err(too_large());
    }
    let mut bytes = Vec::with_capacity(stat.size as usize);
    file.take(limit.saturating_add(1)).read_to_end(&mut bytes)?;
    if bytes.len() > max_bytes {
        return Err(too_large());
    }
    String::from_utf8(bytes).map_err(|err| std::io::Error::new(ErrorKind::InvalidData, err))
}

/// `root` joined with a relative path that stays inside it; empty names the root.
pub(crate) fn resolve(root: &Path, path: &str) -> Result<PathBuf> {
    if Path::new(path)
        .components()
        .any(|part| !matches!(part, Component::Normal(_)))
    {
        return fail(format!("{path} is not a relative path inside the project"));
    }
    Ok(root.join(path))
}

fn relative(root: &Path, path: &Path) -> Option<String> {
    let relative = path.strip_prefix(root).ok()?.to_str()?;
    (!relative.is_empty()).then(|| relative.replace(std::path::MAIN_SEPARATOR, "/"))
}

pub(crate) fn hash(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

/// Binary files carry a NUL early on or are not UTF-8.
pub(crate) fn text(bytes: Vec<u8>) -> Option<String> {
    if bytes[..bytes.len().min(8192)].contains(&0) {
        return None;
    }
    String::from_utf8(bytes).ok()
}

pub(crate) fn is_upload_temp_name(name: &std::ffi::OsStr) -> bool {
    name.to_str()
        .is_some_and(|s| s.starts_with(".tiechui-upload-"))
}

pub(crate) fn is_excluded_rel_path(rel: &Path) -> bool {
    if rel
        .file_name()
        .is_some_and(|name| name == ".git" || is_upload_temp_name(name))
    {
        return true;
    }
    let mut comps = rel.components();
    matches!(
        (comps.next(), comps.next()),
        (Some(Component::Normal(first)), Some(Component::Normal(second)))
            if first.to_string_lossy().eq_ignore_ascii_case(".tiechui")
                && second.to_string_lossy().eq_ignore_ascii_case("worktrees")
    )
}

pub(crate) fn excluded_managed_worktrees(home: Option<&Path>, root: &Path) -> Vec<PathBuf> {
    let Some(home) = home else {
        return Vec::new();
    };
    let root_res = crate::ports::resolve_existing_prefix(root);
    crate::worktree::project_worktree_paths(home, root)
        .into_iter()
        .map(|p| crate::ports::resolve_existing_prefix(&p))
        .filter(|wt_res| {
            !crate::win_path::paths_equal(wt_res, &root_res)
                && crate::win_path::path_starts_with(wt_res, &root_res)
        })
        .collect()
}

fn locate_git_dir(root: &Path) -> Option<PathBuf> {
    let (anc, meta) = root.ancestors().find_map(|anc| {
        std::fs::symlink_metadata(anc.join(".git"))
            .ok()
            .map(|meta| (anc, meta))
    })?;
    if meta.file_type().is_dir() {
        Some(anc.join(".git"))
    } else if meta.file_type().is_file() {
        parse_gitdir_file(anc)
    } else {
        None
    }
}

fn verified_linked_worktree_root(admin_entry: &Path, root_res: &Path) -> Option<PathBuf> {
    let raw = read_bounded_no_follow(&admin_entry.join("gitdir"), MAX_GIT_MARKER_BYTES).ok()?;
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.contains('\0') {
        return None;
    }
    let dot_git = resolve_marker_path(admin_entry, trimmed);
    let wt_canon = dot_git.parent()?.canonicalize().ok()?;
    let wt_res = crate::ports::resolve_existing_prefix(&wt_canon);
    if crate::win_path::paths_equal(&wt_res, root_res)
        || !crate::win_path::path_starts_with(&wt_res, root_res)
    {
        return None;
    }
    let back_ref = parse_gitdir_file(&wt_canon)?;
    let back_res = crate::ports::resolve_existing_prefix(&back_ref);
    let admin_res = crate::ports::resolve_existing_prefix(admin_entry);
    crate::win_path::paths_equal(&back_res, &admin_res).then_some(wt_res)
}

pub(crate) fn nested_linked_worktrees(root: &Path) -> Vec<PathBuf> {
    let Some(git_dir) = locate_git_dir(root) else {
        return Vec::new();
    };
    // Bare repository layouts have no `index` of their own; their worktrees hold the files.
    if std::fs::symlink_metadata(git_dir.join("index")).is_err() {
        return Vec::new();
    }
    let Some(common_dir) = resolve_common_dir(&git_dir) else {
        return Vec::new();
    };
    let Ok(entries) = std::fs::read_dir(common_dir.join("worktrees")) else {
        return Vec::new();
    };
    let root_res = crate::ports::resolve_existing_prefix(root);
    entries
        .flatten()
        .filter(|entry| entry.file_type().is_ok_and(|ft| ft.is_dir()))
        .filter_map(|entry| verified_linked_worktree_root(&entry.path(), &root_res))
        .collect()
}

pub(crate) fn should_skip_workspace_entry(
    root: &Path,
    entry_path: &Path,
    excluded_worktrees: &[PathBuf],
) -> bool {
    if entry_path
        .file_name()
        .is_some_and(|name| name == ".git" || is_upload_temp_name(name))
    {
        return true;
    }
    if let Ok(rel) = entry_path.strip_prefix(root)
        && is_excluded_rel_path(rel)
    {
        return true;
    }
    if !excluded_worktrees.is_empty() {
        let candidate = crate::ports::resolve_existing_prefix(entry_path);
        if excluded_worktrees
            .iter()
            .any(|wt| crate::win_path::path_starts_with(&candidate, wt))
        {
            return true;
        }
    }
    false
}

pub(crate) fn parse_gitdir_file(root: &Path) -> Option<PathBuf> {
    let text = read_bounded_no_follow(&root.join(".git"), MAX_GIT_MARKER_BYTES).ok()?;
    let raw = text.trim().strip_prefix("gitdir:")?.trim();
    if raw.is_empty() || raw.contains('\0') {
        return None;
    }
    Some(resolve_marker_path(root, raw))
}

pub(crate) fn linked_worktree_info_exclude(root: &Path) -> Option<PathBuf> {
    let git_dir = parse_gitdir_file(root)?;
    let common_dir = resolve_common_dir(&git_dir)?;
    let exclude = common_dir.join("info/exclude");
    exclude.is_file().then_some(exclude)
}

fn resolve_marker_path(base: &Path, raw: &str) -> PathBuf {
    let path = Path::new(raw);
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        base.join(path)
    }
}

fn resolve_common_dir(git_dir: &Path) -> Option<PathBuf> {
    match read_bounded_no_follow(&git_dir.join("commondir"), MAX_GIT_MARKER_BYTES) {
        Ok(raw_common) => {
            let trimmed = raw_common.trim();
            if trimmed.is_empty() || trimmed.contains('\0') {
                return None;
            }
            Some(resolve_marker_path(git_dir, trimmed))
        }
        Err(err) if err.kind() == ErrorKind::NotFound => Some(git_dir.to_path_buf()),
        Err(_) => None,
    }
}

pub(crate) fn is_worktrees_holder(root: &Path, path: &Path) -> bool {
    path == root.join(".tiechui") && path.join("worktrees").exists()
}

struct DirIgnores {
    ignore: Option<Gitignore>,
    gitignore: Option<Gitignore>,
}

struct LinkedWorktreeIgnores {
    walk_root: PathBuf,
    ancestor_ignore: Vec<Gitignore>,
    ancestor_gitignore: Vec<Gitignore>,
    info_exclude: Option<Gitignore>,
    deeper_cache: Mutex<HashMap<PathBuf, Arc<DirIgnores>>>,
}

fn load_gitignore(anchor_dir: &Path, file: &Path) -> Option<Gitignore> {
    if !file.is_file() {
        return None;
    }
    let mut builder = GitignoreBuilder::new(anchor_dir);
    let _ = builder.add(file);
    builder.build().ok().filter(|gi| !gi.is_empty())
}

fn load_dir_ignores(dir: &Path) -> DirIgnores {
    DirIgnores {
        ignore: load_gitignore(dir, &dir.join(".ignore")),
        gitignore: load_gitignore(dir, &dir.join(".gitignore")),
    }
}

fn ancestor_dirs_deepest_first(root: &Path, walk_root: &Path) -> Vec<PathBuf> {
    let Ok(rel) = walk_root.strip_prefix(root) else {
        return Vec::new();
    };
    let mut current = root.to_path_buf();
    let mut dirs = vec![current.clone()];
    for comp in rel.components() {
        current.push(comp);
        dirs.push(current.clone());
    }
    dirs.pop();
    dirs.reverse();
    dirs
}

fn first_gitignore_match<'a>(
    matchers: impl Iterator<Item = &'a Gitignore>,
    path: &Path,
    is_dir: bool,
) -> Match<&'a IgnoreGlob> {
    for matcher in matchers {
        let matched = matcher.matched(path, is_dir);
        if !matched.is_none() {
            return matched;
        }
    }
    Match::None
}

impl LinkedWorktreeIgnores {
    fn build(root: &Path, walk_root: &Path) -> Option<Self> {
        let mut ancestor_ignore = Vec::new();
        let mut ancestor_gitignore = Vec::new();
        for dir in ancestor_dirs_deepest_first(root, walk_root) {
            let loaded = load_dir_ignores(&dir);
            if let Some(gi) = loaded.ignore {
                ancestor_ignore.push(gi);
            }
            if let Some(gi) = loaded.gitignore {
                ancestor_gitignore.push(gi);
            }
        }
        let info_exclude =
            linked_worktree_info_exclude(root).and_then(|file| load_gitignore(root, &file));
        if ancestor_ignore.is_empty() && ancestor_gitignore.is_empty() && info_exclude.is_none() {
            return None;
        }
        Some(Self {
            walk_root: walk_root.to_path_buf(),
            ancestor_ignore,
            ancestor_gitignore,
            info_exclude,
            deeper_cache: Mutex::new(HashMap::new()),
        })
    }

    fn dir_ignores(&self, dir: &Path) -> Arc<DirIgnores> {
        if let Some(cached) = crate::lock(&self.deeper_cache).get(dir) {
            return Arc::clone(cached);
        }
        let loaded = Arc::new(load_dir_ignores(dir));
        let mut cache = crate::lock(&self.deeper_cache);
        Arc::clone(cache.entry(dir.to_path_buf()).or_insert(loaded))
    }

    fn deeper_dirs(&self, path: &Path) -> Vec<Arc<DirIgnores>> {
        let mut result = Vec::new();
        let mut current = path.parent();
        while let Some(dir) = current {
            if !dir.starts_with(&self.walk_root) {
                break;
            }
            result.push(self.dir_ignores(dir));
            if dir == self.walk_root {
                break;
            }
            current = dir.parent();
        }
        result
    }

    fn deeper_whitelists(&self, path: &Path, is_dir: bool, allow_gitignore: bool) -> bool {
        let deeper = self.deeper_dirs(path);
        let ignore_match = first_gitignore_match(
            deeper.iter().filter_map(|d| d.ignore.as_ref()),
            path,
            is_dir,
        );
        if !ignore_match.is_none() {
            return ignore_match.is_whitelist();
        }
        allow_gitignore
            && first_gitignore_match(
                deeper.iter().filter_map(|d| d.gitignore.as_ref()),
                path,
                is_dir,
            )
            .is_whitelist()
    }

    fn is_ignored(&self, path: &Path, is_dir: bool) -> bool {
        let anc_ignore = first_gitignore_match(self.ancestor_ignore.iter(), path, is_dir);
        if !anc_ignore.is_none() {
            return anc_ignore.is_ignore() && !self.deeper_whitelists(path, is_dir, false);
        }
        let anc_gi = first_gitignore_match(self.ancestor_gitignore.iter(), path, is_dir);
        if !anc_gi.is_none() {
            return anc_gi.is_ignore() && !self.deeper_whitelists(path, is_dir, true);
        }
        self.info_exclude
            .as_ref()
            .is_some_and(|gi| gi.matched(path, is_dir).is_ignore())
            && !self.deeper_whitelists(path, is_dir, true)
    }
}

fn apply_workspace_entry_filter(
    builder: &mut WalkBuilder,
    root: &Path,
    excluded_wt: &[PathBuf],
    linked_ignores: Option<LinkedWorktreeIgnores>,
) {
    let filter_root = root.to_owned();
    let filter_wt = excluded_wt.to_vec();
    builder.filter_entry(move |entry| {
        if entry.depth() == 0 {
            return true;
        }
        if should_skip_workspace_entry(&filter_root, entry.path(), &filter_wt) {
            return false;
        }
        let Some(ignores) = &linked_ignores else {
            return true;
        };
        let is_dir = entry.file_type().is_some_and(|ft| ft.is_dir());
        !ignores.is_ignored(entry.path(), is_dir)
    });
}

pub(crate) fn workspace_walk(
    root: &Path,
    walk_root: &Path,
    excluded_wt: &[PathBuf],
) -> WalkBuilder {
    let mut builder = WalkBuilder::new(walk_root);
    builder.hidden(false);
    let linked_ignores = if root
        .join(".git")
        .symlink_metadata()
        .is_ok_and(|meta| meta.is_file() || meta.file_type().is_symlink())
    {
        builder.parents(false).require_git(false).git_exclude(false);
        LinkedWorktreeIgnores::build(root, walk_root)
    } else {
        None
    };
    apply_workspace_entry_filter(&mut builder, root, excluded_wt, linked_ignores);
    builder
}

pub(crate) fn workspace_walk_without_gitignore(
    root: &Path,
    walk_root: &Path,
    excluded_wt: &[PathBuf],
) -> WalkBuilder {
    let mut builder = WalkBuilder::new(walk_root);
    builder
        .hidden(false)
        .ignore(false)
        .git_ignore(false)
        .git_global(false)
        .git_exclude(false)
        .parents(false);
    apply_workspace_entry_filter(&mut builder, root, excluded_wt, None);
    builder
}

/// Entries outside `.gitignore`, plus each listed directory's ignored entries, which are not
/// descended into. `.git` and managed `.tiechui/worktrees` checkouts are left out.
pub fn tree(root: &Path) -> Result<FileTree> {
    tree_with_home(None, root)
}

pub fn tree_with_home(home: Option<&Path>, root: &Path) -> Result<FileTree> {
    let excluded_wt = excluded_managed_worktrees(home, root);
    let (mut entries, listed, dirs) = collect_walk_entries(root, &excluded_wt)?;
    append_ignored_children(root, &dirs, &excluded_wt, &listed, &mut entries)?;
    hide_worktrees_holder(root, &mut entries);
    entries.sort_by(|a, b| a.path.cmp(&b.path));
    let truncated = entries.len() >= MAX_ENTRIES;
    entries.truncate(MAX_ENTRIES);
    Ok(FileTree { entries, truncated })
}

fn collect_walk_entries(
    root: &Path,
    excluded_wt: &[PathBuf],
) -> Result<(Vec<FileEntry>, HashSet<PathBuf>, Vec<PathBuf>)> {
    let mut entries = Vec::new();
    let mut listed = HashSet::new();
    let mut dirs = vec![root.to_owned()];
    let walk = workspace_walk(root, root, excluded_wt).build();
    for entry in walk {
        let entry = entry?;
        let Some(path) = relative(root, entry.path()) else {
            continue;
        };
        let dir = entry.file_type().is_some_and(|kind| kind.is_dir());
        if dir {
            dirs.push(entry.path().to_owned());
        }
        listed.insert(entry.into_path());
        entries.push(FileEntry {
            path,
            dir,
            ignored: false,
        });
        if entries.len() >= MAX_ENTRIES {
            break;
        }
    }
    Ok((entries, listed, dirs))
}

fn append_ignored_children(
    root: &Path,
    dirs: &[PathBuf],
    excluded_wt: &[PathBuf],
    listed: &HashSet<PathBuf>,
    entries: &mut Vec<FileEntry>,
) -> Result<()> {
    for dir in dirs {
        for child in std::fs::read_dir(dir)? {
            let child = child?;
            let path = child.path();
            if should_skip_workspace_entry(root, &path, excluded_wt) || listed.contains(&path) {
                continue;
            }
            if let Some(relative) = relative(root, &path) {
                entries.push(FileEntry {
                    path: relative,
                    dir: path.is_dir(),
                    ignored: true,
                });
            }
        }
    }
    Ok(())
}

fn hide_worktrees_holder(root: &Path, entries: &mut Vec<FileEntry>) {
    if is_worktrees_holder(root, &root.join(".tiechui"))
        && !entries.iter().any(|e| e.path.starts_with(".tiechui/"))
    {
        entries.retain(|e| e.path != ".tiechui");
    }
}

/// The entries of a directory inside an ignored one, all ignored.
pub fn list(root: &Path, path: &str) -> Result<Vec<FileEntry>> {
    let mut entries = Vec::new();
    for child in std::fs::read_dir(resolve(root, path)?)? {
        let child = child?;
        if let Some(relative) = relative(root, &child.path()) {
            entries.push(FileEntry {
                path: relative,
                dir: child.path().is_dir(),
                ignored: true,
            });
        }
    }
    entries.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(entries)
}

pub fn read(root: &Path, path: &str) -> Result<FileContent> {
    let path = resolve(root, path)?;
    let size = std::fs::metadata(&path)?.len();
    if size > MAX_READ {
        return fail("The file exceeds 10 MiB");
    }
    let bytes = std::fs::read(&path)?;
    Ok(FileContent {
        hash: hash(&bytes),
        size: bytes.len() as u64,
        text: text(bytes),
    })
}

pub fn write(root: &Path, path: &str, text: &str, expected: Option<&str>) -> Result<WriteResult> {
    let path = resolve(root, path)?;
    if let Some(expected) = expected {
        let current = match std::fs::read(&path) {
            Ok(bytes) => hash(&bytes),
            Err(error) if error.kind() == ErrorKind::NotFound => String::new(),
            Err(error) => return Err(error.into()),
        };
        if current != expected {
            return fail("The file changed on disk");
        }
    }
    std::fs::write(&path, text)?;
    Ok(WriteResult {
        hash: hash(text.as_bytes()),
    })
}

pub fn create(root: &Path, path: &str) -> Result<()> {
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(resolve(root, path)?)?;
    Ok(())
}

pub fn mkdir(root: &Path, path: &str) -> Result<()> {
    Ok(std::fs::create_dir(resolve(root, path)?)?)
}

/// Moves the file or directory to the system trash.
pub fn delete(root: &Path, path: &str) -> Result<()> {
    let path = resolve(root, path)?;
    if path == root {
        return fail("The project root cannot be deleted");
    }
    #[cfg(target_os = "macos")]
    {
        use trash::macos::{DeleteMethod, TrashContextExtMacos};
        let mut context = trash::TrashContext::default();
        // Finder would ask for permission to send it Apple events.
        context.set_delete_method(DeleteMethod::NsFileManager);
        Ok(context.delete(path)?)
    }
    #[cfg(not(target_os = "macos"))]
    Ok(trash::delete(path)?)
}

pub fn rename(root: &Path, from: &str, to: &str) -> Result<()> {
    let (from, to) = (resolve(root, from)?, resolve(root, to)?);
    if to.symlink_metadata().is_ok() {
        return fail(format!("{} exists", to.display()));
    }
    #[expect(
        clippy::disallowed_methods,
        reason = "user-requested file or directory move"
    )]
    Ok(std::fs::rename(from, to)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn read_bounded_no_follow_enforces_size_limit_and_rejects_non_regular_files() {
        let dir = tempfile::tempdir().unwrap();
        let exact = dir.path().join("exact.txt");
        let exact_body = "a".repeat(MAX_GIT_MARKER_BYTES);
        std::fs::write(&exact, &exact_body).unwrap();
        assert_eq!(
            read_bounded_no_follow(&exact, MAX_GIT_MARKER_BYTES).unwrap(),
            exact_body
        );

        let over = dir.path().join("over.txt");
        std::fs::write(&over, "a".repeat(MAX_GIT_MARKER_BYTES + 1)).unwrap();
        assert!(read_bounded_no_follow(&over, MAX_GIT_MARKER_BYTES).is_err());

        let subdir = dir.path().join("subdir");
        std::fs::create_dir(&subdir).unwrap();
        assert!(read_bounded_no_follow(&subdir, MAX_GIT_MARKER_BYTES).is_err());

        #[cfg(unix)]
        {
            let link = dir.path().join("link.txt");
            std::os::unix::fs::symlink(&exact, &link).unwrap();
            assert!(read_bounded_no_follow(&link, MAX_GIT_MARKER_BYTES).is_err());

            let fifo = dir.path().join("pipe.fifo");
            let status = std::process::Command::new("mkfifo")
                .arg(&fifo)
                .status()
                .unwrap();
            assert!(status.success());
            assert!(read_bounded_no_follow(&fifo, MAX_GIT_MARKER_BYTES).is_err());
        }
    }
}
