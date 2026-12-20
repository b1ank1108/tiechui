use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::path::{Component, Path, PathBuf};

use serde::Deserialize;
use serde_json::Value;

use super::cache::{LoadedCache, PhysicalFileId, load_cache, save_cache_atomic};
use super::external_claude::parse_claude_jsonl_file;
use super::external_codex::parse_codex_jsonl_file;
use super::tiechui_parser::parse_tiechui_session_file;
use super::types::{
    CachedFileEntry, FileFingerprint, ParsedUsageFile, ParsedUsageTurn, ScanStats, ScannedFileKind,
    USAGE_CACHE_PROJECTION_VERSION, UsageCacheFile, UsageProjectKind, UsageRecordSource,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UsageScanPaths {
    pub tiechui_home: PathBuf,
    pub claude_dir: Option<PathBuf>,
    pub codex_dir: Option<PathBuf>,
    pub cache_path: PathBuf,
}

impl UsageScanPaths {
    /// Construct scan paths from `tiechui_home`, resolving external Claude Code and Codex
    /// directories via `CLAUDE_CONFIG_DIR` / `CODEX_HOME` with `$HOME/.claude` / `$HOME/.codex`
    /// fallbacks.
    pub fn from_home(tiechui_home: PathBuf) -> Self {
        let user_home = tiechui_config::user_home();
        let claude_dir =
            env_dir("CLAUDE_CONFIG_DIR").or_else(|| user_home.as_ref().map(|h| h.join(".claude")));
        let codex_dir =
            env_dir("CODEX_HOME").or_else(|| user_home.as_ref().map(|h| h.join(".codex")));
        Self::new(tiechui_home, claude_dir, codex_dir)
    }

    pub fn new(
        tiechui_home: PathBuf,
        claude_dir: Option<PathBuf>,
        codex_dir: Option<PathBuf>,
    ) -> Self {
        let cache_path = tiechui_home.join("state").join("usage-cache.json");
        Self {
            tiechui_home,
            claude_dir,
            codex_dir,
            cache_path,
        }
    }
}

fn env_dir(name: &str) -> Option<PathBuf> {
    std::env::var_os(name)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

#[derive(Debug, Clone)]
pub(crate) struct ProjectAttribution {
    pub id: String,
    pub name: String,
    pub kind: UsageProjectKind,
    pub avatar: Option<String>,
}

#[derive(Debug, Clone)]
pub struct ScannedSession {
    pub id: String,
    pub session_id: Option<String>,
    pub session_path: Option<PathBuf>,
    pub first_message: Option<String>,
    pub source: UsageRecordSource,
    pub external_cli: bool,
    pub project_id: String,
    pub project_name: String,
    pub project_kind: UsageProjectKind,
    pub bot_avatar: Option<String>,
    pub turns: Vec<ParsedUsageTurn>,
}

#[derive(Debug, Clone, Default)]
pub struct ScannedCorpus {
    pub sessions: Vec<ScannedSession>,
    pub tiechui_runtime_threads: HashSet<String>,
}

struct DiscoveredFile {
    path: PathBuf,
    cache_key: String,
    kind: ScannedFileKind,
    fingerprint: FileFingerprint,
}

struct ExternalSessionEntry {
    session: ScannedSession,
    fallback_title: String,
}

#[derive(Debug, Clone)]
struct BotMetadata {
    id: String,
    name: String,
    slug: String,
    avatar: Option<String>,
}

#[derive(Debug, Clone)]
struct WorktreeMetadata {
    path: PathBuf,
    project_root: PathBuf,
    owner_bot_id: Option<String>,
}

struct AttributionIndex {
    bots_root: PathBuf,
    bots_by_id: HashMap<String, BotMetadata>,
    bots_by_slug: HashMap<String, BotMetadata>,
    worktrees: Vec<WorktreeMetadata>,
    claude_projects_root: Option<PathBuf>,
}

impl AttributionIndex {
    fn load(paths: &UsageScanPaths) -> Self {
        let bots_root = resolve_existing_prefix(&paths.tiechui_home.join("bots"));
        let mut bots_by_id = HashMap::new();
        let mut bots_by_slug = HashMap::new();
        for bot in load_bots_metadata(&bots_root) {
            bots_by_id.insert(bot.id.clone(), bot.clone());
            bots_by_slug.insert(bot.slug.clone(), bot);
        }
        let worktrees = load_worktree_metadata(&paths.tiechui_home);
        let claude_projects_root = paths
            .claude_dir
            .as_ref()
            .map(|dir| resolve_existing_prefix(&dir.join("projects")));
        Self {
            bots_root,
            bots_by_id,
            bots_by_slug,
            worktrees,
            claude_projects_root,
        }
    }

    fn attribute_tiechui(&self, cwd_raw: Option<&str>) -> ProjectAttribution {
        let Some(cwd_raw) = cwd_raw.filter(|s| !s.trim().is_empty()) else {
            return ProjectAttribution {
                id: "project:unknown".into(),
                name: "Unknown".into(),
                kind: UsageProjectKind::Project,
                avatar: None,
            };
        };
        let cwd = resolve_existing_prefix(Path::new(cwd_raw));

        if let Some(wt) = self
            .worktrees
            .iter()
            .find(|wt| cwd == wt.path || cwd.starts_with(&wt.path))
        {
            if let Some(bot_id) = wt.owner_bot_id.as_deref()
                && let Some(bot) = self.bots_by_id.get(bot_id)
            {
                return ProjectAttribution {
                    id: format!("bot:{}", bot.id),
                    name: bot.name.clone(),
                    kind: UsageProjectKind::Bot,
                    avatar: bot.avatar.clone(),
                };
            }
            return project_from_path(&wt.project_root);
        }

        if let Some(slug) = bot_slug_under(&self.bots_root, &cwd) {
            if let Some(bot) = self.bots_by_slug.get(&slug) {
                return ProjectAttribution {
                    id: format!("bot:{}", bot.id),
                    name: bot.name.clone(),
                    kind: UsageProjectKind::Bot,
                    avatar: bot.avatar.clone(),
                };
            }
            return ProjectAttribution {
                id: format!("bot:{slug}"),
                name: slug,
                kind: UsageProjectKind::Bot,
                avatar: None,
            };
        }

        if let Some(project_root) = detect_worktree_project_root(&cwd) {
            return project_from_path(&project_root);
        }

        project_from_path(&cwd)
    }

    fn attribute_external(&self, cwd_raw: Option<&str>, file_path: &Path) -> ProjectAttribution {
        if let Some(cwd_raw) = cwd_raw.filter(|s| !s.trim().is_empty()) {
            let cwd = resolve_existing_prefix(Path::new(cwd_raw));
            let target = detect_worktree_project_root(&cwd).unwrap_or(cwd);
            let name = folder_basename(&target);
            return ProjectAttribution {
                id: format!("external:{}", target.to_string_lossy()),
                name,
                kind: UsageProjectKind::External,
                avatar: None,
            };
        }
        if let Some(projects_root) = &self.claude_projects_root {
            let resolved_file = resolve_existing_prefix(file_path);
            if let Ok(rel) = resolved_file.strip_prefix(projects_root)
                && let Some(Component::Normal(first)) = rel.components().next()
                && let Some(encoded) = first.to_str().filter(|s| !s.is_empty())
            {
                return ProjectAttribution {
                    id: format!("external:{encoded}"),
                    name: encoded.to_owned(),
                    kind: UsageProjectKind::External,
                    avatar: None,
                };
            }
        }
        ProjectAttribution {
            id: "external:unknown".into(),
            name: "External".into(),
            kind: UsageProjectKind::External,
            avatar: None,
        }
    }
}

pub fn scan_all(paths: &UsageScanPaths) -> (ScannedCorpus, ScanStats) {
    let LoadedCache {
        cache: old_cache,
        invalidated: cache_invalidated,
    } = load_cache(&paths.cache_path);
    let discovered = discover_all_files(paths);
    let mut stats = ScanStats {
        files_discovered: discovered.len(),
        ..ScanStats::default()
    };

    let mut new_cache_files: BTreeMap<String, CachedFileEntry> = BTreeMap::new();
    let mut parsed_files: Vec<(PathBuf, ScannedFileKind, ParsedUsageFile)> =
        Vec::with_capacity(discovered.len());

    for item in discovered {
        if let Some(cached) = old_cache.files.get(&item.cache_key)
            && cached.kind == item.kind
            && cached.fingerprint == item.fingerprint
        {
            stats.cache_hits += 1;
            let parsed = cached.parsed.clone();
            new_cache_files.insert(item.cache_key, cached.clone());
            parsed_files.push((item.path, item.kind, parsed));
            continue;
        }

        stats.files_scanned += 1;
        let parsed = match item.kind {
            ScannedFileKind::TiechuiSession => parse_tiechui_session_file(&item.path, false),
            ScannedFileKind::TiechuiSubagent => parse_tiechui_session_file(&item.path, true),
            ScannedFileKind::ExternalClaude => parse_claude_jsonl_file(&item.path),
            ScannedFileKind::ExternalCodex => parse_codex_jsonl_file(&item.path),
        };
        match parsed {
            Ok(file) => {
                new_cache_files.insert(
                    item.cache_key,
                    CachedFileEntry {
                        kind: item.kind,
                        fingerprint: item.fingerprint,
                        parsed: file.clone(),
                    },
                );
                parsed_files.push((item.path, item.kind, file));
            }
            Err(_) => {
                stats.parse_errors += 1;
            }
        }
    }

    for old_key in old_cache.files.keys() {
        if !new_cache_files.contains_key(old_key) {
            stats.files_removed += 1;
        }
    }

    let dirty = cache_invalidated || stats.files_scanned > 0 || stats.files_removed > 0;
    if dirty {
        let updated = UsageCacheFile {
            projection_version: USAGE_CACHE_PROJECTION_VERSION,
            files: new_cache_files,
        };
        if let Err(err) = save_cache_atomic(&paths.cache_path, &updated) {
            eprintln!(
                "chui: failed to save usage cache {}: {err}",
                paths.cache_path.display()
            );
        }
    }

    let corpus = build_corpus(paths, parsed_files);
    (corpus, stats)
}

fn build_corpus(
    paths: &UsageScanPaths,
    parsed_files: Vec<(PathBuf, ScannedFileKind, ParsedUsageFile)>,
) -> ScannedCorpus {
    let attribution = AttributionIndex::load(paths);

    let mut tiechui_runtime_threads: HashSet<String> = HashSet::new();
    let mut tiechui_sessions: Vec<ScannedSession> = Vec::new();
    let mut tiechui_index_by_id: HashMap<String, usize> = HashMap::new();
    let mut subagent_files: Vec<(PathBuf, ParsedUsageFile)> = Vec::new();
    let mut external_files: Vec<(PathBuf, ScannedFileKind, ParsedUsageFile)> = Vec::new();

    for (path, kind, file) in parsed_files {
        match kind {
            ScannedFileKind::TiechuiSession => {
                for thread_id in &file.runtime_thread_ids {
                    tiechui_runtime_threads.insert(thread_id.clone());
                }
                let attr = attribution.attribute_tiechui(file.cwd.as_deref());
                let idx = tiechui_sessions.len();
                tiechui_index_by_id.insert(file.session_id.clone(), idx);
                tiechui_sessions.push(ScannedSession {
                    id: file.session_id.clone(),
                    session_id: Some(file.session_id),
                    session_path: Some(path),
                    first_message: file.first_message,
                    source: file.source,
                    external_cli: false,
                    project_id: attr.id,
                    project_name: attr.name,
                    project_kind: attr.kind,
                    bot_avatar: attr.avatar,
                    turns: file.turns,
                });
            }
            ScannedFileKind::TiechuiSubagent => {
                subagent_files.push((path, file));
            }
            ScannedFileKind::ExternalClaude | ScannedFileKind::ExternalCodex => {
                external_files.push((path, kind, file));
            }
        }
    }

    for (path, sub) in subagent_files {
        if sub.turns.is_empty() {
            continue;
        }
        if let Some(parent_id) = sub.parent_session_id.as_deref()
            && let Some(&parent_idx) = tiechui_index_by_id.get(parent_id)
        {
            tiechui_sessions[parent_idx].turns.extend(sub.turns);
            continue;
        }
        let attr = attribution.attribute_tiechui(sub.cwd.as_deref());
        tiechui_sessions.push(ScannedSession {
            id: format!("subagent:{}:{}", sub.session_id, path.to_string_lossy()),
            session_id: None,
            session_path: None,
            first_message: sub.first_message,
            source: sub.source,
            external_cli: false,
            project_id: attr.id,
            project_name: attr.name,
            project_kind: attr.kind,
            bot_avatar: attr.avatar,
            turns: sub.turns,
        });
    }

    external_files.sort_by_key(|(path, kind, _)| {
        *kind == ScannedFileKind::ExternalClaude && is_external_claude_subagent_path(path)
    });

    let mut external_sessions: Vec<ExternalSessionEntry> = Vec::new();
    let mut external_index: HashMap<(UsageRecordSource, String), usize> = HashMap::new();
    let mut external_parent_titles: HashMap<(UsageRecordSource, String), String> = HashMap::new();
    let mut seen_external_turn_keys: HashSet<String> = HashSet::new();

    for (path, kind, file) in external_files {
        if tiechui_runtime_threads.contains(&file.session_id) {
            continue;
        }
        let is_subagent =
            kind == ScannedFileKind::ExternalClaude && is_external_claude_subagent_path(&path);
        let key = (file.source, file.session_id.clone());
        if !is_subagent && let Some(title) = file.first_message.as_ref() {
            external_parent_titles
                .entry(key.clone())
                .or_insert_with(|| title.clone());
        }

        let mut unique_turns = Vec::with_capacity(file.turns.len());
        for turn in file.turns {
            if let Some(dedupe_key) = turn.dedupe_key.as_deref() {
                let scoped_key = format!("{}:{dedupe_key}", file.source.as_str());
                if !seen_external_turn_keys.insert(scoped_key) {
                    continue;
                }
            }
            unique_turns.push(turn);
        }
        if unique_turns.is_empty() {
            continue;
        }

        if let Some(&idx) = external_index.get(&key) {
            let existing = &mut external_sessions[idx].session;
            if existing.first_message.is_none() && file.first_message.is_some() {
                existing.first_message = file.first_message;
            }
            existing.turns.extend(unique_turns);
        } else {
            let effective_cwd = file
                .cwd
                .as_deref()
                .or_else(|| unique_turns.iter().rev().find_map(|t| t.cwd.as_deref()));
            let attr = attribution.attribute_external(effective_cwd, &path);
            let idx = external_sessions.len();
            let first_message = if is_subagent {
                external_parent_titles
                    .get(&key)
                    .cloned()
                    .or(file.first_message)
            } else {
                file.first_message
            };
            external_index.insert(key, idx);
            external_sessions.push(ExternalSessionEntry {
                session: ScannedSession {
                    id: format!("ext:{}:{}", file.source.as_str(), file.session_id),
                    session_id: None,
                    session_path: None,
                    first_message,
                    source: file.source,
                    external_cli: true,
                    project_id: attr.id,
                    project_name: attr.name,
                    project_kind: attr.kind,
                    bot_avatar: None,
                    turns: unique_turns,
                },
                fallback_title: file.session_id,
            });
        }
    }

    let mut sessions = tiechui_sessions;
    sessions.extend(external_sessions.into_iter().map(|mut entry| {
        if entry.session.first_message.is_none() {
            entry.session.first_message = Some(entry.fallback_title);
        }
        entry.session
    }));
    ScannedCorpus {
        sessions,
        tiechui_runtime_threads,
    }
}

fn discover_all_files(paths: &UsageScanPaths) -> Vec<DiscoveredFile> {
    let mut out = Vec::new();
    let mut seen_physical = HashSet::new();

    collect_jsonl_files(
        &paths.tiechui_home.join("sessions"),
        ScannedFileKind::TiechuiSession,
        &mut seen_physical,
        &mut out,
    );
    collect_jsonl_files(
        &paths
            .tiechui_home
            .join("state")
            .join("subagents")
            .join("sessions"),
        ScannedFileKind::TiechuiSubagent,
        &mut seen_physical,
        &mut out,
    );

    if let Some(claude_dir) = &paths.claude_dir {
        collect_jsonl_files(
            &claude_dir.join("projects"),
            ScannedFileKind::ExternalClaude,
            &mut seen_physical,
            &mut out,
        );
        collect_jsonl_files(
            &claude_dir.join("transcripts"),
            ScannedFileKind::ExternalClaude,
            &mut seen_physical,
            &mut out,
        );
    }

    if let Some(codex_dir) = &paths.codex_dir {
        collect_jsonl_files(
            &codex_dir.join("sessions"),
            ScannedFileKind::ExternalCodex,
            &mut seen_physical,
            &mut out,
        );
    }

    out.sort_by(|a, b| a.cache_key.cmp(&b.cache_key));
    out
}

fn collect_jsonl_files(
    root: &Path,
    kind: ScannedFileKind,
    seen_physical: &mut HashSet<PhysicalFileId>,
    out: &mut Vec<DiscoveredFile>,
) {
    let Ok(entries) = fs::read_dir(root) else {
        return;
    };
    let mut child_paths: Vec<PathBuf> = entries
        .filter_map(|e| e.ok().map(|entry| entry.path()))
        .collect();
    child_paths.sort();

    for path in child_paths {
        let Ok(sym_meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if sym_meta.file_type().is_symlink() {
            continue;
        }
        if sym_meta.is_dir() {
            collect_jsonl_files(&path, kind, seen_physical, out);
            continue;
        }
        if !sym_meta.is_file() || path.extension().is_none_or(|ext| ext != "jsonl") {
            continue;
        }
        let canonical = path.canonicalize().unwrap_or_else(|_| path.clone());
        let phys = PhysicalFileId::from_path_and_meta(&canonical, &sym_meta);
        if !seen_physical.insert(phys) {
            continue;
        }
        let fingerprint = FileFingerprint::from_path_and_meta(&canonical, &sym_meta);
        let cache_key = canonical.to_string_lossy().into_owned();
        out.push(DiscoveredFile {
            path: canonical,
            cache_key,
            kind,
            fingerprint,
        });
    }
}

#[derive(Deserialize)]
struct RawBotJson {
    id: String,
    name: String,
    slug: String,
    #[serde(default)]
    avatar: Option<String>,
}

fn load_bots_metadata(bots_root: &Path) -> Vec<BotMetadata> {
    let Ok(entries) = fs::read_dir(bots_root) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let dir = entry.path();
        let Ok(meta) = fs::symlink_metadata(&dir) else {
            continue;
        };
        if meta.file_type().is_symlink() || !meta.is_dir() {
            continue;
        }
        let json_path = dir.join("bot.json");
        let Ok(bytes) = fs::read(&json_path) else {
            continue;
        };
        let Ok(parsed) = serde_json::from_slice::<RawBotJson>(&bytes) else {
            continue;
        };
        if parsed.id.is_empty() || parsed.name.is_empty() || parsed.slug.is_empty() {
            continue;
        }
        out.push(BotMetadata {
            id: parsed.id,
            name: parsed.name,
            slug: parsed.slug,
            avatar: parsed.avatar.filter(|s| !s.trim().is_empty()),
        });
    }
    out
}

fn load_worktree_metadata(tiechui_home: &Path) -> Vec<WorktreeMetadata> {
    let registry_path = tiechui_home.join("worktrees").join("registry.json");
    let Ok(bytes) = fs::read(&registry_path) else {
        return Vec::new();
    };
    let Ok(root) = serde_json::from_slice::<Value>(&bytes) else {
        return Vec::new();
    };
    let Some(items) = root.get("worktrees").and_then(Value::as_array) else {
        return Vec::new();
    };
    items
        .iter()
        .filter_map(|item| {
            let path = item.get("path")?.as_str()?;
            let project_root = item.get("project_root")?.as_str()?;
            let owner_bot_id = item
                .get("owner_bot_id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            Some(WorktreeMetadata {
                path: resolve_existing_prefix(Path::new(path)),
                project_root: resolve_existing_prefix(Path::new(project_root)),
                owner_bot_id,
            })
        })
        .collect()
}

fn is_external_claude_subagent_path(path: &Path) -> bool {
    path.parent()
        .and_then(Path::file_name)
        .is_some_and(|name| name == "subagents")
}

fn bot_slug_under(bots_root: &Path, cwd: &Path) -> Option<String> {
    let rel = cwd.strip_prefix(bots_root).ok()?;
    let Component::Normal(first) = rel.components().next()? else {
        return None;
    };
    first.to_str().filter(|s| !s.is_empty()).map(str::to_owned)
}

fn detect_worktree_project_root(cwd: &Path) -> Option<PathBuf> {
    for ancestor in cwd.ancestors() {
        if ancestor.file_name().is_some_and(|n| n == "worktrees")
            && let Some(dot_tiechui) = ancestor.parent()
            && dot_tiechui.file_name().is_some_and(|n| n == ".tiechui")
            && let Some(project_root) = dot_tiechui.parent()
            && !project_root.as_os_str().is_empty()
        {
            return Some(project_root.to_path_buf());
        }
    }
    None
}

fn project_from_path(path: &Path) -> ProjectAttribution {
    ProjectAttribution {
        id: format!("project:{}", path.to_string_lossy()),
        name: folder_basename(path),
        kind: UsageProjectKind::Project,
        avatar: None,
    }
}

fn folder_basename(path: &Path) -> String {
    path.file_name()
        .and_then(|n| n.to_str())
        .filter(|s| !s.is_empty())
        .map_or_else(|| path.to_string_lossy().into_owned(), str::to_owned)
}

fn resolve_existing_prefix(path: &Path) -> PathBuf {
    if let Ok(canon) = path.canonicalize() {
        return canon;
    }
    for ancestor in path.ancestors().skip(1) {
        if ancestor.as_os_str().is_empty() {
            break;
        }
        if let Ok(canon) = ancestor.canonicalize()
            && let Ok(rest) = path.strip_prefix(ancestor)
        {
            return canon.join(rest);
        }
    }
    path.to_path_buf()
}
