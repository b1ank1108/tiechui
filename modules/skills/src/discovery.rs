use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use ignore::gitignore::{Gitignore, GitignoreBuilder};
use tiechui_module_api::{CancellationToken, ToolError};

use crate::frontmatter::LoadOutcome;
use crate::{Diagnostic, Root, Skill, SkillsModule, check, frontmatter};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct FileStat {
    len: u64,
    modified: Option<SystemTime>,
    #[cfg(unix)]
    dev: u64,
    #[cfg(unix)]
    ino: u64,
    #[cfg(unix)]
    ctime: i64,
    #[cfg(unix)]
    ctime_nsec: i64,
}

impl FileStat {
    fn from_metadata(meta: &fs::Metadata) -> Option<Self> {
        let modified = meta.modified().ok()?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            Some(Self {
                len: meta.len(),
                modified: Some(modified),
                dev: meta.dev(),
                ino: meta.ino(),
                ctime: meta.ctime(),
                ctime_nsec: meta.ctime_nsec(),
            })
        }
        #[cfg(not(unix))]
        {
            Some(Self {
                len: meta.len(),
                modified: Some(modified),
            })
        }
    }
}

pub(crate) type SkillCacheKey = (PathBuf, PathBuf, Root);

#[derive(Debug, Clone)]
pub(crate) struct CachedSkill {
    pub(crate) stat: FileStat,
    pub(crate) skill: Skill,
}

pub(crate) type SkillFileCache = HashMap<SkillCacheKey, CachedSkill>;

#[derive(Debug, Clone)]
pub(crate) struct RootBoundary {
    pub base: PathBuf,
    pub canonical_base: PathBuf,
    pub startup_canonical_root: Option<PathBuf>,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct SymlinkPolicy {
    pub root_boundaries: HashMap<PathBuf, RootBoundary>,
    pub approved_symlinks: HashMap<PathBuf, PathBuf>,
}

#[derive(Debug, Default)]
pub(crate) struct RescanReport {
    pub skills: Vec<Skill>,
    pub incomplete_dirs: Vec<PathBuf>,
    pub incomplete_files: Vec<PathBuf>,
    pub rejected_symlink_paths: Vec<PathBuf>,
    pub cache: SkillFileCache,
    #[cfg(test)]
    pub cache_hits: usize,
    #[cfg(test)]
    pub cache_misses: usize,
}

fn canonicalize_or_nearest(path: &Path) -> PathBuf {
    if let Ok(real) = path.canonicalize() {
        return real;
    }
    let mut suffix = Vec::new();
    let mut cursor = path;
    while let Some(parent) = cursor.parent() {
        if let Some(name) = cursor.file_name() {
            suffix.push(name.to_os_string());
        }
        if let Ok(real_parent) = parent.canonicalize() {
            let mut out = real_parent;
            for component in suffix.into_iter().rev() {
                out.push(component);
            }
            return out;
        }
        cursor = parent;
    }
    path.to_path_buf()
}

fn ancestor_segments_below_base<'a>(path: &'a Path, base: &Path) -> Vec<&'a Path> {
    let mut segments = Vec::new();
    let mut cursor = Some(path);
    while let Some(current) = cursor {
        if current == base {
            break;
        }
        segments.push(current);
        cursor = current.parent();
    }
    segments
}

struct RescanPolicy<'a> {
    allowed_roots: Vec<PathBuf>,
    root_boundaries: &'a HashMap<PathBuf, RootBoundary>,
    approved_symlinks: &'a HashMap<PathBuf, PathBuf>,
}

impl<'a> RescanPolicy<'a> {
    fn from_roots(roots: &[Root], policy: &'a SymlinkPolicy) -> Self {
        let mut allowed_roots = Vec::new();
        for root in roots {
            if let Some(boundary) = policy.root_boundaries.get(&root.path) {
                if let Some(startup_real) = &boundary.startup_canonical_root {
                    allowed_roots.push(startup_real.clone());
                }
                if let Ok(rel) = root.path.strip_prefix(&boundary.base) {
                    let expected = boundary.canonical_base.join(rel);
                    if !allowed_roots.contains(&expected) {
                        allowed_roots.push(expected);
                    }
                }
            }
        }
        Self {
            allowed_roots,
            root_boundaries: &policy.root_boundaries,
            approved_symlinks: &policy.approved_symlinks,
        }
    }

    fn has_unapproved_ancestor_symlink(&self, root_path: &Path) -> bool {
        let Some(boundary) = self.root_boundaries.get(root_path) else {
            return true;
        };
        if let Ok(current_base) = boundary.base.canonicalize()
            && current_base != boundary.canonical_base
        {
            return true;
        }
        for segment in ancestor_segments_below_base(root_path, &boundary.base) {
            if let Ok(meta) = fs::symlink_metadata(segment)
                && meta.file_type().is_symlink()
            {
                let approved = segment
                    .canonicalize()
                    .ok()
                    .is_some_and(|real| self.approved_symlinks.get(segment) == Some(&real));
                if !approved {
                    return true;
                }
            }
        }
        false
    }

    fn verify_root_path(&self, root_path: &Path) -> Option<PathBuf> {
        let boundary = self.root_boundaries.get(root_path)?;
        let current_base = boundary.base.canonicalize().ok()?;
        if current_base != boundary.canonical_base {
            return None;
        }
        for segment in ancestor_segments_below_base(root_path, &boundary.base) {
            let meta = fs::symlink_metadata(segment).ok()?;
            if meta.file_type().is_symlink() {
                let real = segment.canonicalize().ok()?;
                if self.approved_symlinks.get(segment) != Some(&real) {
                    return None;
                }
            }
        }
        let real_root = root_path.canonicalize().ok()?;
        let expected_local = root_path
            .strip_prefix(&boundary.base)
            .ok()
            .map(|rel| boundary.canonical_base.join(rel));
        let matches_startup = boundary.startup_canonical_root.as_ref() == Some(&real_root);
        let matches_local = expected_local.as_ref() == Some(&real_root);
        (matches_startup || matches_local).then_some(real_root)
    }

    fn allows_symlink(&self, link_path: &Path, real_target: &Path, is_root: bool) -> bool {
        if self.approved_symlinks.get(link_path) == Some(&real_target.to_path_buf()) {
            return true;
        }
        if is_root {
            return false;
        }
        self.allowed_roots
            .iter()
            .any(|allowed| real_target.starts_with(allowed))
    }

    fn allows_resolved_file(&self, real_file: &Path) -> bool {
        self.allowed_roots
            .iter()
            .any(|allowed| real_file.starts_with(allowed))
            || self
                .approved_symlinks
                .values()
                .any(|approved| real_file.starts_with(approved))
    }
}

pub(crate) fn verify_skill_path_allowed(
    skill: &Skill,
    roots: &[Root],
    policy: &SymlinkPolicy,
) -> Result<(), ToolError> {
    let rescan_policy = RescanPolicy::from_roots(roots, policy);
    if rescan_policy.verify_root_path(&skill.root.path).is_none() {
        return Err(ToolError(format!(
            "Skill {} root escapes approved skill roots",
            skill.name
        )));
    }
    let stop_at = policy
        .root_boundaries
        .get(&skill.root.path)
        .map(|boundary| boundary.base.as_path())
        .unwrap_or(skill.root.path.as_path());
    for path in ancestor_segments_below_base(&skill.path, stop_at) {
        let is_root_or_above = !path.starts_with(&skill.root.path) || path == skill.root.path;
        if let Ok(meta) = fs::symlink_metadata(path)
            && meta.file_type().is_symlink()
        {
            let real = path
                .canonicalize()
                .map_err(|e| ToolError(format!("Cannot load skill {}: {e}", skill.name)))?;
            if !rescan_policy.allows_symlink(path, &real, is_root_or_above) {
                return Err(ToolError(format!(
                    "Skill {} symlink target escapes approved skill roots",
                    skill.name
                )));
            }
        }
    }
    let real = skill
        .path
        .canonicalize()
        .map_err(|e| ToolError(format!("Cannot load skill {}: {e}", skill.name)))?;
    if !rescan_policy.allows_resolved_file(&real) {
        return Err(ToolError(format!(
            "Skill {} path escapes approved skill roots",
            skill.name
        )));
    }
    Ok(())
}

pub(crate) fn rescan(
    roots: &[Root],
    policy: &SymlinkPolicy,
    cache: &SkillFileCache,
    cancel: &CancellationToken,
) -> Result<RescanReport, ToolError> {
    let mut loaded = SkillsModule::default();
    let mut files = HashSet::new();
    let mut next_cache = SkillFileCache::new();
    let rescan_policy = RescanPolicy::from_roots(roots, policy);
    let mut report = RescanReport::default();
    for root in roots {
        check(cancel)?;
        if rescan_policy.has_unapproved_ancestor_symlink(&root.path)
            || (root.path.symlink_metadata().is_ok()
                && rescan_policy.verify_root_path(&root.path).is_none())
        {
            report.rejected_symlink_paths.push(root.path.clone());
            continue;
        }
        let mut scan = Scan {
            root,
            cancel,
            result: &mut loaded,
            files: &mut files,
            active: HashSet::new(),
            rules: Vec::new(),
            record_symlinks: None,
            rescan_policy: Some(&rescan_policy),
            report: Some(&mut report),
            read_cache: Some(cache),
            write_cache: &mut next_cache,
        };
        scan.directory(&root.path, true, true)?;
    }
    report.skills = loaded.skills;
    report.cache = next_cache;
    Ok(report)
}

pub(crate) fn load(
    roots: &[(Root, PathBuf)],
    result: &mut SkillsModule,
    cancel: &CancellationToken,
) -> Result<(SymlinkPolicy, SkillFileCache), ToolError> {
    let mut files = HashSet::new();
    let mut policy = SymlinkPolicy::default();
    let mut file_cache = SkillFileCache::new();
    for (root, base) in roots {
        check(cancel)?;
        let canonical_base = canonicalize_or_nearest(base);
        for segment in ancestor_segments_below_base(&root.path, base) {
            if let Ok(meta) = fs::symlink_metadata(segment)
                && meta.file_type().is_symlink()
                && let Ok(real) = segment.canonicalize()
            {
                policy.approved_symlinks.insert(segment.to_path_buf(), real);
            }
        }
        let startup_canonical_root = root.path.canonicalize().ok();
        policy.root_boundaries.insert(
            root.path.clone(),
            RootBoundary {
                base: base.clone(),
                canonical_base,
                startup_canonical_root,
            },
        );
        let mut scan = Scan {
            root,
            cancel,
            result,
            files: &mut files,
            active: HashSet::new(),
            rules: Vec::new(),
            record_symlinks: Some(&mut policy.approved_symlinks),
            rescan_policy: None,
            report: None,
            read_cache: None,
            write_cache: &mut file_cache,
        };
        scan.directory(&root.path, true, true)?;
    }
    Ok((policy, file_cache))
}

struct Scan<'a> {
    root: &'a Root,
    cancel: &'a CancellationToken,
    result: &'a mut SkillsModule,
    files: &'a mut HashSet<PathBuf>,
    active: HashSet<PathBuf>,
    rules: Vec<String>,
    record_symlinks: Option<&'a mut HashMap<PathBuf, PathBuf>>,
    rescan_policy: Option<&'a RescanPolicy<'a>>,
    report: Option<&'a mut RescanReport>,
    read_cache: Option<&'a SkillFileCache>,
    write_cache: &'a mut SkillFileCache,
}

impl Scan<'_> {
    fn mark_incomplete_dir(&mut self, dir: &Path) {
        if let Some(report) = self.report.as_deref_mut() {
            report.incomplete_dirs.push(dir.to_owned());
        }
    }

    fn mark_incomplete_file(&mut self, path: &Path) {
        if let Some(report) = self.report.as_deref_mut() {
            report.incomplete_files.push(path.to_owned());
        }
    }

    fn mark_rejected_symlink(&mut self, path: &Path) {
        self.result.diagnostics.push(Diagnostic::warning(
            path,
            "rejecting skill symlink target outside approved roots",
        ));
        if let Some(report) = self.report.as_deref_mut() {
            report.rejected_symlink_paths.push(path.to_owned());
        }
    }

    fn directory(&mut self, dir: &Path, root_files: bool, is_root: bool) -> Result<(), ToolError> {
        check(self.cancel)?;
        let meta = match fs::symlink_metadata(dir) {
            Ok(meta) => meta,
            Err(error) => {
                if error.kind() != ErrorKind::NotFound {
                    self.mark_incomplete_dir(dir);
                }
                return Ok(());
            }
        };
        let is_symlink = meta.file_type().is_symlink();
        let real = match dir.canonicalize() {
            Ok(real) => real,
            Err(error) => {
                if error.kind() != ErrorKind::NotFound {
                    self.mark_incomplete_dir(dir);
                }
                return Ok(());
            }
        };
        if is_symlink {
            if let Some(approved) = self.record_symlinks.as_deref_mut() {
                approved.insert(dir.to_owned(), real.clone());
            }
            if let Some(policy) = self.rescan_policy
                && !policy.allows_symlink(dir, &real, is_root)
            {
                self.mark_rejected_symlink(dir);
                return Ok(());
            }
        }
        if !self.active.insert(real.clone()) {
            self.result.diagnostics.push(Diagnostic::warning(
                dir,
                "skipping skill directory symlink cycle",
            ));
            return Ok(());
        }
        let result = self.entries(dir, root_files);
        self.active.remove(&real);
        result
    }

    fn entries(&mut self, dir: &Path, root_files: bool) -> Result<(), ToolError> {
        let entries = match fs::read_dir(dir) {
            Ok(entries) => entries,
            Err(error) => {
                if error.kind() != ErrorKind::NotFound {
                    self.mark_incomplete_dir(dir);
                }
                return Ok(());
            }
        };
        let mut paths = Vec::new();
        for entry in entries {
            check(self.cancel)?;
            match entry {
                Ok(entry) => paths.push(entry.path()),
                Err(error) => {
                    if error.kind() != ErrorKind::NotFound {
                        self.mark_incomplete_dir(dir);
                    }
                }
            }
        }
        paths.sort();
        let matcher = self.matcher(dir)?;
        let declared = dir.join("SKILL.md");
        if paths.contains(&declared) {
            match fs::metadata(&declared) {
                Ok(meta) if meta.is_file() && !ignored(&matcher, &declared, false) => {
                    self.file(&declared)?;
                    return Ok(());
                }
                Err(error) if error.kind() != ErrorKind::NotFound => {
                    self.mark_incomplete_file(&declared);
                    return Ok(());
                }
                _ => {}
            }
        }
        for path in paths {
            check(self.cancel)?;
            let name = path.file_name().unwrap_or_default().to_string_lossy();
            if name.starts_with('.') || name == "node_modules" {
                continue;
            }
            let metadata = match path.metadata() {
                Ok(metadata) => metadata,
                Err(error) => {
                    if error.kind() != ErrorKind::NotFound {
                        self.mark_incomplete_dir(&path);
                        self.mark_incomplete_file(&path);
                    }
                    continue;
                }
            };
            if ignored(&matcher, &path, metadata.is_dir()) {
                continue;
            }
            if metadata.is_dir() {
                self.directory(&path, false, false)?;
            } else if metadata.is_file() && root_files && name.ends_with(".md") {
                self.file(&path)?;
            }
        }
        Ok(())
    }

    fn file(&mut self, path: &Path) -> Result<(), ToolError> {
        let meta = match fs::symlink_metadata(path) {
            Ok(meta) => meta,
            Err(error) => {
                if error.kind() != ErrorKind::NotFound {
                    self.mark_incomplete_file(path);
                }
                return Ok(());
            }
        };
        let is_symlink = meta.file_type().is_symlink();
        let real = match path.canonicalize() {
            Ok(real) => real,
            Err(error) => {
                if error.kind() != ErrorKind::NotFound {
                    self.mark_incomplete_file(path);
                }
                return Ok(());
            }
        };
        if is_symlink {
            if let Some(approved) = self.record_symlinks.as_deref_mut() {
                approved.insert(path.to_owned(), real.clone());
            }
            if let Some(policy) = self.rescan_policy
                && !policy.allows_symlink(path, &real, false)
            {
                self.mark_rejected_symlink(path);
                return Ok(());
            }
        }
        if !self.files.insert(real.clone()) {
            return Ok(());
        }
        let file_stat = fs::metadata(&real)
            .ok()
            .and_then(|target_meta| FileStat::from_metadata(&target_meta));
        let cache_key = (path.to_owned(), real, self.root.clone());
        if let (Some(stat), Some(cache)) = (&file_stat, self.read_cache)
            && let Some(cached) = cache.get(&cache_key)
            && cached.stat == *stat
        {
            #[cfg(test)]
            if let Some(report) = self.report.as_deref_mut() {
                report.cache_hits += 1;
            }
            self.write_cache.insert(cache_key, cached.clone());
            self.result.skills.push(cached.skill.clone());
            return Ok(());
        }
        #[cfg(test)]
        if let Some(report) = self.report.as_deref_mut() {
            report.cache_misses += 1;
        }
        match frontmatter::load(path, self.root, &mut self.result.diagnostics, self.cancel)? {
            LoadOutcome::Loaded(skill) => {
                if let Some(stat) = file_stat {
                    self.write_cache.insert(
                        cache_key,
                        CachedSkill {
                            stat,
                            skill: skill.clone(),
                        },
                    );
                }
                self.result.skills.push(skill);
            }
            LoadOutcome::Skipped => {}
            LoadOutcome::Incomplete => self.mark_incomplete_file(path),
        }
        Ok(())
    }

    fn matcher(&mut self, dir: &Path) -> Result<Gitignore, ToolError> {
        let raw_prefix = dir
            .strip_prefix(&self.root.path)
            .unwrap_or(dir)
            .to_string_lossy();
        #[cfg(windows)]
        let prefix = raw_prefix.replace('\\', "/");
        #[cfg(not(windows))]
        let prefix = raw_prefix.into_owned();
        let prefix = if prefix.is_empty() {
            prefix
        } else {
            format!("{prefix}/")
        };
        for filename in [".gitignore", ".ignore", ".fdignore"] {
            check(self.cancel)?;
            let Ok(content) = fs::read_to_string(dir.join(filename)) else {
                continue;
            };
            for line in content.lines() {
                check(self.cancel)?;
                if line.trim().is_empty() || line.trim().starts_with('#') {
                    continue;
                }
                let (negated, pattern) = if let Some(pattern) = line.strip_prefix('!') {
                    ("!", pattern)
                } else {
                    ("", line)
                };
                let pattern = if pattern.starts_with("\\!") {
                    &pattern[1..]
                } else {
                    pattern
                };
                let pattern = pattern.strip_prefix('/').unwrap_or(pattern);
                self.rules.push(format!("{negated}{prefix}{pattern}"));
            }
        }
        let mut builder = GitignoreBuilder::new(&self.root.path);
        for rule in &self.rules {
            check(self.cancel)?;
            let _ = builder.add_line(None, rule);
        }
        builder
            .build()
            .map_err(|error| ToolError(error.to_string()))
    }
}

fn ignored(matcher: &Gitignore, path: &Path, directory: bool) -> bool {
    matcher
        .matched_path_or_any_parents(path, directory)
        .is_ignore()
}
