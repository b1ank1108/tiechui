use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use ignore::gitignore::{Gitignore, GitignoreBuilder};
use tiechui_plugin_api::{CancellationToken, ToolError};

use crate::frontmatter::LoadOutcome;
use crate::{Diagnostic, Root, Skill, SkillsModule, check, frontmatter};

#[derive(Debug, Clone, Default)]
pub(crate) struct SymlinkPolicy {
    pub approved_symlinks: HashMap<PathBuf, PathBuf>,
}

#[derive(Debug, Default)]
pub(crate) struct RescanReport {
    pub skills: Vec<Skill>,
    pub incomplete_dirs: Vec<PathBuf>,
    pub incomplete_files: Vec<PathBuf>,
    pub rejected_symlink_paths: Vec<PathBuf>,
}

struct RescanPolicy<'a> {
    allowed_roots: Vec<PathBuf>,
    approved_symlinks: &'a HashMap<PathBuf, PathBuf>,
}

impl<'a> RescanPolicy<'a> {
    fn from_roots(roots: &[Root], policy: &'a SymlinkPolicy) -> Self {
        let mut allowed_roots = Vec::new();
        for root in roots {
            let Ok(meta) = fs::symlink_metadata(&root.path) else {
                continue;
            };
            let Ok(real) = root.path.canonicalize() else {
                continue;
            };
            if !meta.file_type().is_symlink()
                || policy.approved_symlinks.get(&root.path) == Some(&real)
            {
                allowed_roots.push(real);
            }
        }
        Self {
            allowed_roots,
            approved_symlinks: &policy.approved_symlinks,
        }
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
    let mut cursor = Some(skill.path.as_path());
    while let Some(path) = cursor {
        let is_root = path == skill.root.path;
        if let Ok(meta) = fs::symlink_metadata(path)
            && meta.file_type().is_symlink()
        {
            let real = path
                .canonicalize()
                .map_err(|e| ToolError(format!("Cannot load skill {}: {e}", skill.name)))?;
            if !rescan_policy.allows_symlink(path, &real, is_root) {
                return Err(ToolError(format!(
                    "Skill {} symlink target escapes approved skill roots",
                    skill.name
                )));
            }
        }
        if is_root {
            break;
        }
        cursor = path.parent();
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
    cancel: &CancellationToken,
) -> Result<RescanReport, ToolError> {
    let mut loaded = SkillsModule::default();
    let mut files = HashSet::new();
    let rescan_policy = RescanPolicy::from_roots(roots, policy);
    let mut report = RescanReport::default();
    for root in roots {
        check(cancel)?;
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
        };
        scan.directory(&root.path, true, true)?;
    }
    report.skills = loaded.skills;
    Ok(report)
}

pub(crate) fn load(
    roots: &[Root],
    result: &mut SkillsModule,
    cancel: &CancellationToken,
) -> Result<SymlinkPolicy, ToolError> {
    let mut files = HashSet::new();
    let mut policy = SymlinkPolicy::default();
    for root in roots {
        check(cancel)?;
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
        };
        scan.directory(&root.path, true, true)?;
    }
    Ok(policy)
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
        if !self.files.insert(real) {
            return Ok(());
        }
        match frontmatter::load(path, self.root, &mut self.result.diagnostics, self.cancel)? {
            LoadOutcome::Loaded(skill) => self.result.skills.push(skill),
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
